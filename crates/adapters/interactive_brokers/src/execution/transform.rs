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

use ibapi::orders::{Action, Order as IBOrder, OrderType as IbApiOrderType, TimeInForce};
use nautilus_core::UnixNanos;
use nautilus_model::{
    enums::{
        OrderSide, OrderType as NautilusOrderType, TimeInForce as NautilusTimeInForce, TriggerType,
    },
    orders::{Order as NautilusOrder, any::OrderAny},
    types::{Price, Quantity},
};
use rust_decimal::{Decimal, prelude::ToPrimitive};

use super::parse::order_ref_reads_back;
use crate::{
    common::enums::{IbAction, IbOrderType, IbTimeInForce, IbTriggerMethod},
    providers::instruments::InteractiveBrokersInstrumentProvider,
};

mod policy;
mod tags;

pub(crate) use self::policy::quote_quantity_denial;
use self::{
    policy::{
        apply_crypto_order_policy, apply_display_quantity_policy, apply_expire_time_policy,
        apply_oca_policy, apply_quantity_policy, apply_trailing_order_policy, deny_hidden_order,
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
    // A reference that reads back as another ID loses this order's fills and can name another
    // order
    anyhow::ensure!(
        order_ref_reads_back(order_ref),
        "Client order ID {order_ref} cannot be an IB order reference: a final `:` and digits are dropped when it is read back"
    );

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
        order_type: Some(order_type.ibapi_order_type()),
        limit_price,
        aux_price,
        tif,
        order_ref: order_ref.to_string(),
        account: String::new(),
        ..Default::default()
    };

    apply_expire_time_policy(&mut ib_order, order);
    if matches!(
        order.order_type(),
        NautilusOrderType::StopMarket
            | NautilusOrderType::StopLimit
            | NautilusOrderType::MarketIfTouched
            | NautilusOrderType::LimitIfTouched
    ) {
        ib_order.trigger_method = order
            .trigger_type()
            .map_or_default(trigger_type_to_ib_trigger_method);
    }
    apply_trailing_order_policy(&mut ib_order, order, price_magnifier)?;
    apply_display_quantity_policy(&mut ib_order, order);
    apply_oca_policy(&mut ib_order, order);

    let trigger_overridden = apply_ib_order_tags(&mut ib_order, order.tags())?;
    if !trigger_overridden
        && matches!(
            ib_order.order_type,
            Some(
                IbApiOrderType::Stop
                    | IbApiOrderType::StopLimit
                    | IbApiOrderType::StopWithProtection
                    | IbApiOrderType::MarketIfTouched
                    | IbApiOrderType::LimitIfTouched
                    | IbApiOrderType::TrailingStop
                    | IbApiOrderType::TrailingStopLimit
            )
        )
        && let Some(trigger @ (TriggerType::MarkPrice | TriggerType::IndexPrice)) =
            order.trigger_type()
    {
        anyhow::bail!("IB does not support trigger type {trigger}");
    }

    if ib_order.limit_price.is_none()
        && ib_order.limit_price_offset.is_none()
        && order.limit_offset().is_some()
        && let Some(offset_type) = order.trailing_offset_type()
    {
        anyhow::bail!("IB does not support limit offset type {offset_type}");
    }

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
    apply_crypto_order_policy(&ib_order, order, instrument_provider)?;

    Ok(ib_order)
}

/// Returns the display size that `order` requests at `quantity`, which may show the full quantity.
///
/// # Errors
///
/// Returns an error if the tags are invalid, or if IB would show the whole `quantity` of an order
/// whose display quantity is below it.
pub(super) fn requested_display_size(
    order: &OrderAny,
    quantity: Quantity,
) -> anyhow::Result<Option<i32>> {
    let (order_type, ..) = transform_order_type(
        order.order_type(),
        order.time_in_force(),
        order.price(),
        order.trigger_price(),
        1,
    );
    let mut ib_order = IBOrder {
        order_type: Some(order_type.ibapi_order_type()),
        display_size: order.display_qty().map(convert_display_qty),
        ..Default::default()
    };

    apply_ib_order_tags(&mut ib_order, order.tags())?;

    // A cash-quantity order has its own refusal
    if ib_order.display_size == Some(0) && !order.is_quote_quantity() {
        deny_hidden_order(&ib_order, order.display_qty(), quantity)?;
    }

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

/// Transform Nautilus order type to IB order type and prices.
fn transform_order_type(
    order_type: NautilusOrderType,
    time_in_force: NautilusTimeInForce,
    price: Option<Price>,
    trigger_price: Option<Price>,
    price_magnifier: i32,
) -> (IbOrderType, Option<f64>, Option<f64>) {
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

    (ib_order_type, limit_price, aux_price)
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
    use ibapi::{contracts::TagValue, orders::OrderCondition};
    use nautilus_model::{
        enums::{
            ContingencyType, OrderSide, OrderType, TimeInForce as NautilusTimeInForce,
            TrailingOffsetType,
        },
        identifiers::{ClientOrderId, InstrumentId, OrderListId, Symbol as NautilusSymbol, Venue},
        instruments::{Instrument, InstrumentAny, stubs::equity_aapl},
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
    use crate::{
        common::enums::{
            IbBuilderTimeInForce, IbOrderOpenClose, IbOrderOrigin, IbReferencePriceType,
            IbRiskAversion, IbRule80A, IbShortSaleSlot, IbTwapStrategyType, IbVolatilityType,
        },
        config::InteractiveBrokersInstrumentProviderConfig,
    };

    fn create_quote_quantity_order(
        side: OrderSide,
        order_type: OrderType,
        tags_json: Option<&str>,
        display_qty: Option<&str>,
    ) -> (OrderAny, InteractiveBrokersInstrumentProvider) {
        let pair = crate::stubs::currency_pair("EUR", "USD", 5, "0.00005");
        let instrument_id = pair.id();
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        provider.insert_test_instrument(pair, 12_087_792, 1);
        provider.insert_test_contract(
            instrument_id,
            ibapi::contracts::Contract {
                contract_id: 12_087_792,
                security_type: Some(ibapi::contracts::SecurityType::ForexPair),
                ..Default::default()
            },
        );

        let mut builder = OrderTestBuilder::new(order_type);
        builder
            .instrument_id(instrument_id)
            .side(side)
            .quantity(Quantity::from("30000"))
            .price(Price::from("1.15000"))
            .trigger_price(Price::from("1.15000"))
            .trailing_offset(dec!(0.001))
            .limit_offset(dec!(0.001))
            .trailing_offset_type(TrailingOffsetType::Price)
            .quote_quantity(true);

        if let Some(display_qty) = display_qty {
            builder.display_qty(Quantity::from(display_qty));
        }

        if let Some(tags_json) = tags_json {
            builder.tags(vec![Ustr::from(&format!("IBOrderTags:{tags_json}"))]);
        }

        // The model takes a display quantity above the quantity only after a reduction
        let mut order = builder.build();
        order.set_quantity(Quantity::from("20000"));

        (order, provider)
    }

    #[rstest]
    #[case::digit_suffix("hedge:1", false)]
    #[case::digit_suffix_after_colon("O-1:hedge:7", false)]
    #[case::text_suffix("O-1:hedge", true)]
    #[case::empty_suffix("O-1:", true)]
    fn test_order_reference_must_read_back_as_written(
        #[case] order_ref: &str,
        #[case] accepted: bool,
    ) {
        let (order, provider) =
            create_quote_quantity_order(OrderSide::Buy, OrderType::Market, None, None);

        let result = nautilus_order_to_ib_order(&order, &provider, 1, order_ref);

        match result {
            Ok(ib_order) => {
                assert!(accepted);
                assert_eq!(ib_order.order_ref, order_ref);
            }
            Err(e) => {
                assert!(!accepted);
                assert_eq!(
                    e.to_string(),
                    format!(
                        "Client order ID {order_ref} cannot be an IB order reference: a final `:` and digits are dropped when it is read back"
                    )
                );
            }
        }
    }

    #[rstest]
    #[case::market(OrderType::Market, None, None)]
    #[case::market_tagged_display_size(OrderType::Market, Some(r#"{"displaySize": 5}"#), None)]
    #[case::stop_market_display_qty(OrderType::StopMarket, None, Some("5000"))]
    #[case::market_if_touched_tagged_display_size(
        OrderType::MarketIfTouched,
        Some(r#"{"displaySize": 5}"#),
        None
    )]
    #[case::trailing_stop_market_display_qty(OrderType::TrailingStopMarket, None, Some("5000"))]
    #[case::limit(OrderType::Limit, None, None)]
    #[case::limit_tagged_no_display_size(OrderType::Limit, Some(r#"{"displaySize": 0}"#), None)]
    #[case::limit_tagged_market(
        OrderType::Limit,
        Some(r#"{"orderType": "MKT", "displaySize": 5}"#),
        None
    )]
    #[case::limit_shows_quantity(OrderType::Limit, None, Some("20000"))]
    #[case::limit_shows_above_quantity(OrderType::Limit, None, Some("30000"))]
    fn test_quote_quantity_forex_order_maps_to_cash_qty(
        #[case] order_type: OrderType,
        #[case] tags_json: Option<&str>,
        #[case] display_qty: Option<&str>,
        #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    ) {
        let (order, provider) =
            create_quote_quantity_order(side, order_type, tags_json, display_qty);

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("cash quantity is valid on a forex pair");

        assert_eq!(ib_order.cash_qty, Some(20_000.0));
        assert_eq!(ib_order.total_quantity, 0.0);
        assert_eq!(ib_order.display_size, IBOrder::default().display_size);
    }

    #[rstest]
    #[case::limit_tagged_below_quantity(OrderType::Limit, Some(r#"{"displaySize": 5}"#), None)]
    #[case::limit_tagged_above_quantity(OrderType::Limit, Some(r#"{"displaySize": 30000}"#), None)]
    #[case::limit_tagged_over_full_display_qty(
        OrderType::Limit,
        Some(r#"{"displaySize": 5}"#),
        Some("20000")
    )]
    #[case::limit_display_qty(OrderType::Limit, None, Some("5000"))]
    #[case::limit_hidden_display_qty(OrderType::Limit, None, Some("0"))]
    #[case::stop_limit(OrderType::StopLimit, None, Some("5000"))]
    #[case::limit_if_touched(OrderType::LimitIfTouched, None, Some("5000"))]
    #[case::trailing_stop_limit(OrderType::TrailingStopLimit, None, Some("5000"))]
    #[case::market_to_limit(OrderType::MarketToLimit, None, Some("5000"))]
    #[case::market_tagged_limit(
        OrderType::Market,
        Some(r#"{"orderType": "LMT", "displaySize": 5}"#),
        None
    )]
    fn test_quote_quantity_order_hiding_quantity_on_book_is_denied(
        #[case] order_type: OrderType,
        #[case] tags_json: Option<&str>,
        #[case] display_qty: Option<&str>,
        #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    ) {
        let (order, provider) =
            create_quote_quantity_order(side, order_type, tags_json, display_qty);
        let instrument_id = order.instrument_id();

        let err = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect_err("the order must not reach IB showing its full size");

        assert_eq!(
            format!("{err:#}"),
            format!(
                "UNSUPPORTED_QUOTE_QUANTITY: The Interactive Brokers adapter sends no display size with a quote quantity (`cash_qty`); {instrument_id} must use the base quantity, or drop `display_qty` and the `displaySize` tag"
            )
        );
    }

    #[rstest]
    #[case::sell_tagged_buy(
        OrderSide::Sell,
        Some(r#"{"action":"BUY"}"#),
        "IBOrderTags action BUY conflicts with the SELL order side"
    )]
    #[case::buy_tagged_sell(
        OrderSide::Buy,
        Some(r#"{"action":"SELL"}"#),
        "IBOrderTags action SELL conflicts with the BUY order side"
    )]
    #[case::tagged_cash_qty(
        OrderSide::Buy,
        Some(r#"{"cashQty":5.0}"#),
        "IBOrderTags cannot set cash_qty, which the adapter sets from the order"
    )]
    fn test_quote_quantity_order_is_denied_before_submission(
        #[case] side: OrderSide,
        #[case] tags_json: Option<&str>,
        #[case] expected: &str,
    ) {
        let (order, provider) =
            create_quote_quantity_order(side, OrderType::Market, tags_json, None);

        let err = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect_err("the quote quantity order must be denied");

        let message = format!("{err:#}");
        assert_eq!(message, expected);
    }

    #[rstest]
    fn test_quote_quantity_on_stock_is_denied() {
        let instrument = equity_aapl();
        let instrument_id = instrument.id;
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        provider.insert_test_instrument(InstrumentAny::Equity(instrument), 265_598, 1);
        provider.insert_test_contract(
            instrument_id,
            ibapi::contracts::Contract {
                contract_id: 265_598,
                security_type: Some(ibapi::contracts::SecurityType::Stock),
                ..Default::default()
            },
        );
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1000"))
            .quote_quantity(true)
            .build();

        let err = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect_err("IB rejects a cash quantity on stocks");

        assert_eq!(
            format!("{err:#}"),
            format!(
                "UNSUPPORTED_QUOTE_QUANTITY: Interactive Brokers only accepts a quote quantity (`cash_qty`) for forex pairs and crypto market buy orders; {instrument_id} must use the base quantity"
            )
        );
    }

    fn create_crypto_order(
        side: OrderSide,
        order_type: OrderType,
        time_in_force: NautilusTimeInForce,
        quote_quantity: bool,
    ) -> (OrderAny, InteractiveBrokersInstrumentProvider) {
        let pair = crate::stubs::currency_pair("BTC", "USD", 2, "0.01");
        let instrument_id = pair.id();
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();
        provider.insert_test_instrument(pair, 479_624_278, 1);
        provider.insert_test_contract(
            instrument_id,
            ibapi::contracts::Contract {
                contract_id: 479_624_278,
                security_type: Some(ibapi::contracts::SecurityType::Crypto),
                ..Default::default()
            },
        );

        let mut builder = OrderTestBuilder::new(order_type);
        builder
            .instrument_id(instrument_id)
            .side(side)
            .quantity(Quantity::from(if quote_quantity { "10" } else { "0.001" }))
            .quote_quantity(quote_quantity)
            .time_in_force(time_in_force);

        if order_type == OrderType::Limit {
            builder.price(Price::from("10000.00"));
        }

        if time_in_force == NautilusTimeInForce::Gtd {
            builder.expire_time(UnixNanos::from(1_795_651_200_000_000_000));
        }

        (builder.build(), provider)
    }

    // The time in force values and quantities paper TWS accepted for BTC/USD and ETH/USD on PAXOS
    // on 2026-11-25
    #[rstest]
    #[case::buy_limit_ioc(OrderSide::Buy, OrderType::Limit, NautilusTimeInForce::Ioc, false)]
    #[case::sell_limit_day(OrderSide::Sell, OrderType::Limit, NautilusTimeInForce::Day, false)]
    #[case::sell_limit_gtc(OrderSide::Sell, OrderType::Limit, NautilusTimeInForce::Gtc, false)]
    #[case::sell_limit_gtd(OrderSide::Sell, OrderType::Limit, NautilusTimeInForce::Gtd, false)]
    #[case::sell_limit_ioc(OrderSide::Sell, OrderType::Limit, NautilusTimeInForce::Ioc, false)]
    #[case::sell_market_ioc(OrderSide::Sell, OrderType::Market, NautilusTimeInForce::Ioc, false)]
    #[case::buy_market_ioc_quote(OrderSide::Buy, OrderType::Market, NautilusTimeInForce::Ioc, true)]
    fn test_crypto_order_accepted_by_ib_is_sent(
        #[case] side: OrderSide,
        #[case] order_type: OrderType,
        #[case] time_in_force: NautilusTimeInForce,
        #[case] quote_quantity: bool,
    ) {
        let (order, provider) =
            create_crypto_order(side, order_type, time_in_force, quote_quantity);

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("IB accepts this crypto order");

        assert_eq!(ib_order.tif, transform_time_in_force(time_in_force));
        if quote_quantity {
            assert_eq!(ib_order.cash_qty, Some(10.0));
            assert_eq!(ib_order.total_quantity, 0.0);
        } else {
            assert_eq!(ib_order.cash_qty, None);
            assert_eq!(ib_order.total_quantity, 0.001);
        }
    }

    // Paper TWS refused each of these BTC/USD orders on PAXOS on 2026-11-25 with 201 ("The crypto
    // buy order must be Minutes or IOC", "The crypto MKT order must be IOC", or "The
    // time-in-force FOK is invalid"), 10289 ("You must set Cash Quantity for this order"), or
    // 10244 ("Cash Quantity cannot be used for this order")
    #[rstest]
    #[case::buy_limit_day(
        OrderSide::Buy,
        OrderType::Limit,
        NautilusTimeInForce::Day,
        false,
        "VALIDATION_FAILED: Interactive Brokers accepts a crypto buy order only with IOC, or with its Minutes time in force, which Nautilus does not have; the order has DAY"
    )]
    #[case::buy_limit_gtc(
        OrderSide::Buy,
        OrderType::Limit,
        NautilusTimeInForce::Gtc,
        false,
        "VALIDATION_FAILED: Interactive Brokers accepts a crypto buy order only with IOC, or with its Minutes time in force, which Nautilus does not have; the order has GTC"
    )]
    #[case::buy_limit_gtd(
        OrderSide::Buy,
        OrderType::Limit,
        NautilusTimeInForce::Gtd,
        false,
        "VALIDATION_FAILED: Interactive Brokers accepts a crypto buy order only with IOC, or with its Minutes time in force, which Nautilus does not have; the order has GTD"
    )]
    #[case::buy_market_quote_gtc(
        OrderSide::Buy,
        OrderType::Market,
        NautilusTimeInForce::Gtc,
        true,
        "VALIDATION_FAILED: Interactive Brokers accepts a crypto market order only with IOC; the order has GTC"
    )]
    #[case::sell_market_day(
        OrderSide::Sell,
        OrderType::Market,
        NautilusTimeInForce::Day,
        false,
        "VALIDATION_FAILED: Interactive Brokers accepts a crypto market order only with IOC; the order has DAY"
    )]
    #[case::sell_limit_fok(
        OrderSide::Sell,
        OrderType::Limit,
        NautilusTimeInForce::Fok,
        false,
        "VALIDATION_FAILED: Interactive Brokers does not accept FOK for crypto orders"
    )]
    #[case::buy_market_base_quantity(
        OrderSide::Buy,
        OrderType::Market,
        NautilusTimeInForce::Ioc,
        false,
        "VALIDATION_FAILED: Interactive Brokers requires a quote quantity (`cash_qty`) for a crypto market buy order"
    )]
    #[case::sell_market_quote(
        OrderSide::Sell,
        OrderType::Market,
        NautilusTimeInForce::Ioc,
        true,
        "UNSUPPORTED_QUOTE_QUANTITY: Interactive Brokers only accepts a quote quantity (`cash_qty`) for forex pairs and crypto market buy orders; BTC/USD.IDEALPRO must use the base quantity"
    )]
    #[case::buy_limit_quote(
        OrderSide::Buy,
        OrderType::Limit,
        NautilusTimeInForce::Ioc,
        true,
        "UNSUPPORTED_QUOTE_QUANTITY: Interactive Brokers only accepts a quote quantity (`cash_qty`) for forex pairs and crypto market buy orders; BTC/USD.IDEALPRO must use the base quantity"
    )]
    fn test_crypto_order_refused_by_ib_is_denied(
        #[case] side: OrderSide,
        #[case] order_type: OrderType,
        #[case] time_in_force: NautilusTimeInForce,
        #[case] quote_quantity: bool,
        #[case] expected: &str,
    ) {
        let (order, provider) =
            create_crypto_order(side, order_type, time_in_force, quote_quantity);

        let err = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect_err("IB refuses this crypto order");

        assert_eq!(format!("{err:#}"), expected);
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

        assert_eq!(ib_order.order_type, "MKT".parse().ok());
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

        assert_eq!(ib_order.order_type, "MTL".parse().ok());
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

        assert_eq!(ib_order.order_type, "LMT".parse().ok());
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

        assert_eq!(ib_order.order_type, "REL".parse().ok());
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
            ibapi::orders::ShortSaleSlot::ThirdParty {
                designated_location: "SLB".to_string(),
            }
        );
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
        assert_eq!(
            ib_order.delta_neutral,
            Some(ibapi::orders::DeltaNeutralHedge {
                aux_price: Some(1.25),
                ..ibapi::orders::DeltaNeutralHedge::new(ibapi::orders::OrderType::Market)
            })
        );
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
        assert_eq!(ib_order.adjusted_order_type, "STP".parse().ok());
        assert_eq!(ib_order.trigger_price, Some(149.0));
        assert!(ib_order.conditions_ignore_rth);
        assert_eq!(ib_order.use_price_mgmt_algo, Some(true));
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

    fn transform_order_with_tags(tags: &serde_json::Value) -> anyhow::Result<IBOrder> {
        let order = create_test_order_with_tags(&tags.to_string());
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
    }

    #[rstest]
    #[case::customer(IbOrderOrigin::Customer, ibapi::orders::OrderOrigin::Customer)]
    #[case::firm(IbOrderOrigin::Firm, ibapi::orders::OrderOrigin::Firm)]
    fn test_tags_apply_origin_from_enum(
        #[case] origin: IbOrderOrigin,
        #[case] expected: ibapi::orders::OrderOrigin,
    ) {
        let ib_order = transform_order_with_tags(&serde_json::json!({"origin": origin.as_i32()}))
            .expect("order transform should succeed");

        assert_eq!(ib_order.origin, expected);
    }

    #[rstest]
    #[case::none(IbShortSaleSlot::None, ibapi::orders::ShortSaleSlot::None)]
    #[case::broker(IbShortSaleSlot::Broker, ibapi::orders::ShortSaleSlot::Broker)]
    #[case::third_party(
        IbShortSaleSlot::ThirdParty,
        ibapi::orders::ShortSaleSlot::ThirdParty { designated_location: String::new() }
    )]
    fn test_tags_apply_short_sale_slot_from_enum(
        #[case] slot: IbShortSaleSlot,
        #[case] expected: ibapi::orders::ShortSaleSlot,
    ) {
        let ib_order =
            transform_order_with_tags(&serde_json::json!({"shortSaleSlot": slot.as_i32()}))
                .expect("order transform should succeed");

        assert_eq!(ib_order.short_sale_slot, expected);
    }

    #[rstest]
    #[case::location_before_slot(
        serde_json::json!({"designatedLocation": "SLB", "shortSaleSlot": 2}),
        ibapi::orders::ShortSaleSlot::ThirdParty { designated_location: "SLB".to_string() }
    )]
    #[case::slot_by_name(
        serde_json::json!({"shortSaleSlot": "ThirdParty", "designatedLocation": "LOC"}),
        ibapi::orders::ShortSaleSlot::ThirdParty { designated_location: "LOC".to_string() }
    )]
    #[case::location_without_slot_is_dropped(
        serde_json::json!({"designatedLocation": "SLB"}),
        ibapi::orders::ShortSaleSlot::None
    )]
    #[case::location_with_broker_slot_is_dropped(
        serde_json::json!({"shortSaleSlot": 1, "designatedLocation": "SLB"}),
        ibapi::orders::ShortSaleSlot::Broker
    )]
    fn test_tags_combine_short_sale_slot_and_designated_location(
        #[case] tags: serde_json::Value,
        #[case] expected: ibapi::orders::ShortSaleSlot,
    ) {
        let ib_order = transform_order_with_tags(&tags).expect("order transform should succeed");

        assert_eq!(ib_order.short_sale_slot, expected);
    }

    #[rstest]
    #[case::slot_then_location(
        &[serde_json::json!({"shortSaleSlot": 2}), serde_json::json!({"designatedLocation": "SLB"})],
        ibapi::orders::ShortSaleSlot::ThirdParty { designated_location: "SLB".to_string() }
    )]
    #[case::location_then_slot(
        &[serde_json::json!({"designatedLocation": "SLB"}), serde_json::json!({"shortSaleSlot": 2})],
        ibapi::orders::ShortSaleSlot::ThirdParty { designated_location: "SLB".to_string() }
    )]
    #[case::later_location_replaces(
        &[
            serde_json::json!({"shortSaleSlot": 2, "designatedLocation": "SLB"}),
            serde_json::json!({"designatedLocation": "LOC"}),
        ],
        ibapi::orders::ShortSaleSlot::ThirdParty { designated_location: "LOC".to_string() }
    )]
    fn test_tags_gather_short_sale_slot_across_tags(
        #[case] tag_sets: &[serde_json::Value],
        #[case] expected: ibapi::orders::ShortSaleSlot,
    ) {
        let ib_order =
            transform_order_with_tag_sets(tag_sets).expect("order transform should succeed");

        assert_eq!(ib_order.short_sale_slot, expected);
    }

    #[rstest]
    #[case::unmodeled_slot(serde_json::json!({"shortSaleSlot": 7}), "Invalid IBOrderTags field short_sale_slot: 7")]
    #[case::null_slot(serde_json::json!({"shortSaleSlot": null}), "Invalid IBOrderTags field short_sale_slot: null")]
    #[case::numeric_location(
        serde_json::json!({"designatedLocation": 5}),
        "Invalid IBOrderTags field designated_location: 5"
    )]
    fn test_tags_reject_invalid_short_sale_slot_fields(
        #[case] tags: serde_json::Value,
        #[case] expected: &str,
    ) {
        let err = transform_order_with_tags(&tags).unwrap_err();

        assert_eq!(err.to_string(), expected);
    }

    #[rstest]
    #[case::camel(serde_json::json!({"refFuturesConId": 5}))]
    #[case::snake(serde_json::json!({"ref_futures_con_id": 5}))]
    #[case::renamed(serde_json::json!({"refFuturesContractId": 5}))]
    fn test_tags_set_ref_futures_contract_id(#[case] tags: serde_json::Value) {
        let ib_order = transform_order_with_tags(&tags).expect("order transform should succeed");

        assert_eq!(ib_order.ref_futures_contract_id, Some(5));
    }

    #[rstest]
    #[case::group_only(
        serde_json::json!({"ocaGroup": "G1"}),
        ibapi::orders::OcaType::ReduceWithoutBlock
    )]
    #[case::group_with_type_none(
        serde_json::json!({"ocaGroup": "G1", "ocaType": 0}),
        ibapi::orders::OcaType::ReduceWithoutBlock
    )]
    #[case::group_with_type(
        serde_json::json!({"ocaGroup": "G1", "ocaType": 2}),
        ibapi::orders::OcaType::ReduceWithBlock
    )]
    #[case::no_group(serde_json::json!({"displaySize": 5}), ibapi::orders::OcaType::None)]
    fn test_tags_never_leave_an_oca_group_without_a_type(
        #[case] tags: serde_json::Value,
        #[case] expected: ibapi::orders::OcaType,
    ) {
        let ib_order = transform_order_with_tags(&tags).expect("order transform should succeed");

        assert_eq!(ib_order.oca_type, expected);
    }

    #[rstest]
    fn test_tags_set_every_delta_neutral_hedge_field() {
        let ib_order = transform_order_with_tags(&serde_json::json!({
            "deltaNeutralDesignatedLocation": "SLB",
            "deltaNeutralShortSaleSlot": 2,
            "deltaNeutralShortSale": true,
            "deltaNeutralOpenClose": "C",
            "deltaNeutralClearingIntent": "Away",
            "deltaNeutralClearingAccount": "CLR1",
            "deltaNeutralSettlingFirm": "FIRM1",
            "deltaNeutralConId": 265_598,
            "deltaNeutralAuxPrice": 0.35,
            "deltaNeutralOrderType": "REL",
        }))
        .expect("order transform should succeed");

        assert_eq!(
            ib_order.delta_neutral,
            Some(ibapi::orders::DeltaNeutralHedge {
                order_type: ibapi::orders::OrderType::Relative,
                aux_price: Some(0.35),
                contract_id: 265_598,
                settling_firm: "FIRM1".to_string(),
                clearing_account: "CLR1".to_string(),
                clearing_intent: "Away".to_string(),
                open_close: Some(ibapi::orders::OrderOpenClose::Close),
                short_sale: ibapi::orders::HedgeShortSale::ThirdParty {
                    designated_location: "SLB".to_string(),
                },
            })
        );
        assert!(ib_order.is_delta_neutral());
    }

    #[rstest]
    #[case::not_a_short_sale(false, 2, "SLB", ibapi::orders::HedgeShortSale::No)]
    #[case::no_slot(true, 0, "", ibapi::orders::HedgeShortSale::SlotUnset)]
    #[case::broker(true, 1, "", ibapi::orders::HedgeShortSale::Broker)]
    #[case::third_party(
        true,
        2,
        "SLB",
        ibapi::orders::HedgeShortSale::ThirdParty { designated_location: "SLB".to_string() }
    )]
    #[case::unmodeled_slot(
        true,
        7,
        "LOC",
        ibapi::orders::HedgeShortSale::Unknown { slot: 7, designated_location: "LOC".to_string() }
    )]
    fn test_tags_map_delta_neutral_short_sale_fields(
        #[case] short_sale: bool,
        #[case] slot: i32,
        #[case] location: &str,
        #[case] expected: ibapi::orders::HedgeShortSale,
    ) {
        let ib_order = transform_order_with_tags(&serde_json::json!({
            "deltaNeutralOrderType": "MKT",
            "deltaNeutralShortSale": short_sale,
            "deltaNeutralShortSaleSlot": slot,
            "deltaNeutralDesignatedLocation": location,
        }))
        .expect("order transform should succeed");

        assert_eq!(
            ib_order.delta_neutral.map(|hedge| hedge.short_sale),
            Some(expected)
        );
    }

    fn transform_order_with_tag_sets(tag_sets: &[serde_json::Value]) -> anyhow::Result<IBOrder> {
        let instrument_id = InstrumentId::new(NautilusSymbol::from("AAPL"), Venue::from("NASDAQ"));
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from(100))
            .price(Price::from("150.00"))
            .tags(
                tag_sets
                    .iter()
                    .map(|tags| Ustr::from(&format!("IBOrderTags:{tags}")))
                    .collect(),
            )
            .build();
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
    }

    // The hedge fields of an order come from all its tags, so a field in a later tag changes the
    // hedge an earlier tag set and keeps its other fields, whichever tag holds which field
    #[rstest]
    #[case::update(
        &[
            serde_json::json!({"deltaNeutralOrderType": "REL", "deltaNeutralConId": 11, "deltaNeutralShortSale": true, "deltaNeutralShortSaleSlot": 1}),
            serde_json::json!({"deltaNeutralAuxPrice": 0.5, "deltaNeutralConId": 12}),
        ],
        ibapi::orders::DeltaNeutralHedge {
            aux_price: Some(0.5),
            contract_id: 12,
            short_sale: ibapi::orders::HedgeShortSale::Broker,
            ..ibapi::orders::DeltaNeutralHedge::new(ibapi::orders::OrderType::Relative)
        }
    )]
    #[case::short_sale_flag_after_slot(
        &[
            serde_json::json!({"deltaNeutralOrderType": "MKT", "deltaNeutralShortSaleSlot": 2, "deltaNeutralDesignatedLocation": "SLB"}),
            serde_json::json!({"deltaNeutralShortSale": true}),
        ],
        ibapi::orders::DeltaNeutralHedge {
            short_sale: ibapi::orders::HedgeShortSale::ThirdParty {
                designated_location: "SLB".to_string(),
            },
            ..ibapi::orders::DeltaNeutralHedge::new(ibapi::orders::OrderType::Market)
        }
    )]
    #[case::slot_after_short_sale_flag(
        &[
            serde_json::json!({"deltaNeutralShortSale": true}),
            serde_json::json!({"deltaNeutralOrderType": "MKT", "deltaNeutralShortSaleSlot": 2, "deltaNeutralDesignatedLocation": "SLB"}),
        ],
        ibapi::orders::DeltaNeutralHedge {
            short_sale: ibapi::orders::HedgeShortSale::ThirdParty {
                designated_location: "SLB".to_string(),
            },
            ..ibapi::orders::DeltaNeutralHedge::new(ibapi::orders::OrderType::Market)
        }
    )]
    #[case::order_type_in_a_later_tag(
        &[
            serde_json::json!({"deltaNeutralConId": 77, "deltaNeutralClearingIntent": "Away"}),
            serde_json::json!({"deltaNeutralOrderType": "LMT"}),
        ],
        ibapi::orders::DeltaNeutralHedge {
            contract_id: 77,
            clearing_intent: "Away".to_string(),
            ..ibapi::orders::DeltaNeutralHedge::new(ibapi::orders::OrderType::Limit)
        }
    )]
    fn test_tags_gather_the_delta_neutral_hedge_across_tags(
        #[case] tag_sets: &[serde_json::Value],
        #[case] expected: ibapi::orders::DeltaNeutralHedge,
    ) {
        let ib_order =
            transform_order_with_tag_sets(tag_sets).expect("order transform should succeed");

        assert_eq!(ib_order.delta_neutral, Some(expected));
    }

    // The hedge is set through the flat fields only: the whole-hedge object would be replaced by
    // them, or by no hedge, without a word
    #[rstest]
    #[case::camel_case("deltaNeutral")]
    #[case::snake_case("delta_neutral")]
    #[case::pascal_case("DeltaNeutral")]
    fn test_tags_reject_the_delta_neutral_hedge_as_one_object(#[case] key: &str) {
        let hedge = serde_json::json!({"order_type": "MKT", "aux_price": null, "con_id": 0});
        let expected = format!(
            "IBOrderTags cannot set the delta-neutral hedge as one {key} object; set it through the deltaNeutral* fields, starting with deltaNeutralOrderType"
        );

        let alone = transform_order_with_tags(&serde_json::json!({ key: hedge }))
            .expect_err("the object must be rejected");
        let with_flat_fields = transform_order_with_tags(
            &serde_json::json!({ key: hedge, "deltaNeutralOrderType": "MKT" }),
        )
        .expect_err("the object must be rejected beside flat fields");
        let in_another_tag = transform_order_with_tag_sets(&[
            serde_json::json!({"deltaNeutralOrderType": "MKT"}),
            serde_json::json!({ key: hedge }),
        ])
        .expect_err("the object must be rejected in a later tag");

        assert_eq!(format!("{alone:#}"), expected);
        assert_eq!(format!("{with_flat_fields:#}"), expected);
        assert_eq!(format!("{in_another_tag:#}"), expected);
    }

    #[rstest]
    #[case::aux_price(serde_json::json!({"deltaNeutralAuxPrice": 0.5}))]
    #[case::con_id(serde_json::json!({"deltaNeutralConId": 11}))]
    #[case::clearing_intent(serde_json::json!({"deltaNeutralClearingIntent": "IB"}))]
    #[case::short_sale(serde_json::json!({"deltaNeutralShortSale": true}))]
    #[case::short_sale_slot(serde_json::json!({"deltaNeutralShortSaleSlot": 2}))]
    #[case::designated_location(serde_json::json!({"deltaNeutralDesignatedLocation": "SLB"}))]
    #[case::null_order_type(
        serde_json::json!({"deltaNeutralOrderType": null, "deltaNeutralConId": 11})
    )]
    fn test_tags_reject_delta_neutral_fields_without_an_order_type(
        #[case] tags: serde_json::Value,
    ) {
        let err = transform_order_with_tags(&tags).expect_err("the tag set must be rejected");

        assert_eq!(
            format!("{err:#}"),
            "IBOrderTags delta-neutral hedge fields need delta_neutral_order_type"
        );
    }

    #[rstest]
    fn test_tags_leave_no_delta_neutral_hedge_without_its_fields() {
        let ib_order = transform_order_with_tags(&serde_json::json!({
            "deltaNeutralOrderType": null,
            "deltaNeutralShortSale": false,
        }))
        .expect("order transform should succeed");

        assert_eq!(ib_order.delta_neutral, None);
        assert!(!ib_order.is_delta_neutral());
    }

    #[rstest]
    fn test_tags_reject_a_delta_neutral_field_of_the_wrong_type() {
        let err = transform_order_with_tags(&serde_json::json!({
            "deltaNeutralOrderType": "MKT",
            "deltaNeutralConId": "abc",
        }))
        .expect_err("the tag set must be rejected");

        assert!(
            format!("{err:#}").starts_with("Invalid IBOrderTags field delta_neutral_con_id: "),
            "unexpected reason: {err:#}"
        );
    }

    #[rstest]
    #[case::daily(IbVolatilityType::Daily, ibapi::orders::VolatilityType::Daily)]
    #[case::annual(IbVolatilityType::Annual, ibapi::orders::VolatilityType::Annual)]
    fn test_tags_apply_volatility_type_from_enum(
        #[case] volatility_type: IbVolatilityType,
        #[case] expected: ibapi::orders::VolatilityType,
    ) {
        let ib_order = transform_order_with_tags(
            &serde_json::json!({"volatilityType": volatility_type.as_i32()}),
        )
        .expect("order transform should succeed");

        assert_eq!(ib_order.volatility_type, Some(expected));
    }

    #[rstest]
    #[case::average_of_nbbo(
        IbReferencePriceType::AverageOfNbbo,
        ibapi::orders::ReferencePriceType::AverageOfNBBO
    )]
    #[case::nbbo(IbReferencePriceType::Nbbo, ibapi::orders::ReferencePriceType::NBBO)]
    fn test_tags_apply_reference_price_type_from_enum(
        #[case] reference_price_type: IbReferencePriceType,
        #[case] expected: ibapi::orders::ReferencePriceType,
    ) {
        let ib_order = transform_order_with_tags(
            &serde_json::json!({"referencePriceType": reference_price_type.as_i32()}),
        )
        .expect("order transform should succeed");

        assert_eq!(ib_order.reference_price_type, Some(expected));
    }

    #[rstest]
    #[case::individual(IbRule80A::Individual, ibapi::orders::Rule80A::Individual)]
    #[case::agency(IbRule80A::Agency, ibapi::orders::Rule80A::Agency)]
    #[case::agent_other_member(
        IbRule80A::AgentOtherMember,
        ibapi::orders::Rule80A::AgentOtherMember
    )]
    #[case::individual_ptia(IbRule80A::IndividualPtia, ibapi::orders::Rule80A::IndividualPTIA)]
    #[case::agency_ptia(IbRule80A::AgencyPtia, ibapi::orders::Rule80A::AgencyPTIA)]
    #[case::agent_other_member_ptia(
        IbRule80A::AgentOtherMemberPtia,
        ibapi::orders::Rule80A::AgentOtherMemberPTIA
    )]
    #[case::individual_pt(IbRule80A::IndividualPt, ibapi::orders::Rule80A::IndividualPT)]
    #[case::agency_pt(IbRule80A::AgencyPt, ibapi::orders::Rule80A::AgencyPT)]
    #[case::agent_other_member_pt(
        IbRule80A::AgentOtherMemberPt,
        ibapi::orders::Rule80A::AgentOtherMemberPT
    )]
    fn test_tags_apply_rule_80a_from_enum(
        #[case] rule_80a: IbRule80A,
        #[case] expected: ibapi::orders::Rule80A,
    ) {
        let ib_order =
            transform_order_with_tags(&serde_json::json!({"rule80A": rule_80a.as_str()}))
                .expect("order transform should succeed");

        assert_eq!(ib_order.rule_80_a, Some(expected));
    }

    #[rstest]
    #[case::open(IbOrderOpenClose::Open, ibapi::orders::OrderOpenClose::Open)]
    #[case::close(IbOrderOpenClose::Close, ibapi::orders::OrderOpenClose::Close)]
    fn test_tags_apply_open_close_from_enum(
        #[case] open_close: IbOrderOpenClose,
        #[case] expected: ibapi::orders::OrderOpenClose,
    ) {
        let ib_order =
            transform_order_with_tags(&serde_json::json!({"openClose": open_close.as_str()}))
                .expect("order transform should succeed");

        assert_eq!(ib_order.open_close, Some(expected));
    }

    #[rstest]
    #[case::day(IbBuilderTimeInForce::Day, TimeInForce::Day)]
    #[case::good_till_cancel(IbBuilderTimeInForce::GoodTillCancel, TimeInForce::GoodTillCanceled)]
    #[case::immediate_or_cancel(
        IbBuilderTimeInForce::ImmediateOrCancel,
        TimeInForce::ImmediateOrCancel
    )]
    #[case::good_till_date(IbBuilderTimeInForce::GoodTillDate, TimeInForce::GoodTillDate)]
    #[case::fill_or_kill(IbBuilderTimeInForce::FillOrKill, TimeInForce::FillOrKill)]
    #[case::day_till_canceled(IbBuilderTimeInForce::DayTillCanceled, TimeInForce::DayTillCanceled)]
    #[case::auction(IbBuilderTimeInForce::Auction, TimeInForce::Auction)]
    #[case::opening_auction(IbBuilderTimeInForce::OpeningAuction, TimeInForce::OnOpen)]
    fn test_tags_apply_time_in_force_from_builder_enum(
        #[case] tif: IbBuilderTimeInForce,
        #[case] expected: TimeInForce,
    ) {
        let ib_order = transform_order_with_tags(&serde_json::json!({"tif": tif.as_str()}))
            .expect("order transform should succeed");

        assert_eq!(ib_order.tif, expected);
    }

    #[rstest]
    fn test_tags_reject_good_till_crossing_time_in_force() {
        let err = transform_order_with_tags(
            &serde_json::json!({"tif": IbBuilderTimeInForce::GoodTillCrossing.as_str()}),
        )
        .expect_err("the tag must be rejected");

        assert_eq!(format!("{err:#}"), "Invalid IBOrderTags field tif: \"GTX\"");
    }

    #[rstest]
    #[case::marketable(IbTwapStrategyType::Marketable, "Marketable")]
    #[case::matching_midpoint(IbTwapStrategyType::MatchingMidpoint, "Matching Midpoint")]
    #[case::matching_same_side(IbTwapStrategyType::MatchingSameSide, "Matching Same Side")]
    #[case::matching_last(IbTwapStrategyType::MatchingLast, "Matching Last")]
    fn test_tags_apply_twap_strategy_type_algo_param_from_enum(
        #[case] strategy_type: IbTwapStrategyType,
        #[case] expected: &str,
    ) {
        let ib_order = transform_order_with_tags(&serde_json::json!({
            "algoStrategy": "Twap",
            "algoParams": [{"tag": "strategyType", "value": strategy_type.as_str()}],
        }))
        .expect("order transform should succeed");

        assert_eq!(ib_order.algo_strategy, "Twap");
        assert_eq!(
            ib_order.algo_params,
            vec![TagValue {
                tag: "strategyType".to_string(),
                value: expected.to_string(),
            }]
        );
    }

    #[rstest]
    #[case::get_done(IbRiskAversion::GetDone, "Get Done")]
    #[case::aggressive(IbRiskAversion::Aggressive, "Aggressive")]
    #[case::neutral(IbRiskAversion::Neutral, "Neutral")]
    #[case::passive(IbRiskAversion::Passive, "Passive")]
    fn test_tags_apply_risk_aversion_algo_param_from_enum(
        #[case] risk_aversion: IbRiskAversion,
        #[case] expected: &str,
    ) {
        let ib_order = transform_order_with_tags(&serde_json::json!({
            "algoStrategy": "ArrivalPx",
            "algoParams": [{"tag": "riskAversion", "value": risk_aversion.as_str()}],
        }))
        .expect("order transform should succeed");

        assert_eq!(ib_order.algo_strategy, "ArrivalPx");
        assert_eq!(
            ib_order.algo_params,
            vec![TagValue {
                tag: "riskAversion".to_string(),
                value: expected.to_string(),
            }]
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
        assert_eq!(
            requested_display_size(&order, order.quantity()).unwrap(),
            Some(40)
        );
    }

    fn create_display_order(
        order_type: OrderType,
        quantity: &str,
        display_qty: Option<&str>,
        time_in_force: NautilusTimeInForce,
        tags_json: Option<&str>,
    ) -> OrderAny {
        let mut builder = OrderTestBuilder::new(order_type);
        builder
            .instrument_id(InstrumentId::new(
                NautilusSymbol::from("AAPL"),
                Venue::from("NASDAQ"),
            ))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(quantity))
            .price(Price::from("150.00"))
            .trigger_price(Price::from("150.00"))
            .trailing_offset(dec!(1))
            .limit_offset(dec!(1))
            .trailing_offset_type(TrailingOffsetType::Price)
            .time_in_force(time_in_force);

        if let Some(display_qty) = display_qty {
            builder.display_qty(Quantity::from(display_qty));
        }

        if let Some(tags_json) = tags_json {
            builder.tags(vec![Ustr::from(&format!("IBOrderTags:{tags_json}"))]);
        }

        builder.build()
    }

    #[rstest]
    #[case::limit_hidden(OrderType::Limit, "0", None)]
    #[case::limit_half_unit(OrderType::Limit, "0.5", None)]
    #[case::stop_limit(OrderType::StopLimit, "0", None)]
    #[case::limit_if_touched(OrderType::LimitIfTouched, "0", None)]
    #[case::trailing_stop_limit(OrderType::TrailingStopLimit, "0", None)]
    #[case::market_to_limit(OrderType::MarketToLimit, "0", None)]
    #[case::stop_market_tagged_limit(OrderType::StopMarket, "0", Some(r#"{"orderType": "LMT"}"#))]
    #[case::tagged_display_size(OrderType::Limit, "0", Some(r#"{"displaySize": 5}"#))]
    fn test_display_qty_below_one_unit_is_denied(
        #[case] order_type: OrderType,
        #[case] display_qty: &str,
        #[case] tags_json: Option<&str>,
    ) {
        let order = create_display_order(
            order_type,
            "100",
            Some(display_qty),
            NautilusTimeInForce::Gtc,
            tags_json,
        );
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let err = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect_err("IB reads a display size of 0 as unset and shows the whole order");

        assert_eq!(
            format!("{err:#}"),
            format!(
                "VALIDATION_FAILED: Interactive Brokers cannot hide an order: a display size of 0 is unset there and shows the whole order; `display_qty` {display_qty} is below one whole unit, so use at least 1, drop `display_qty`, or hide the whole order with the `hidden` order tag"
            )
        );
    }

    #[rstest]
    #[case::stop_market(
        OrderType::StopMarket,
        "100",
        Some("0"),
        NautilusTimeInForce::Gtc,
        None
    )]
    #[case::limit_tagged_market_if_touched(
        OrderType::Limit,
        "100",
        Some("0.5"),
        NautilusTimeInForce::Gtc,
        Some(r#"{"orderType": "MIT"}"#)
    )]
    #[case::trailing_stop_market(
        OrderType::TrailingStopMarket,
        "100",
        Some("0"),
        NautilusTimeInForce::Gtc,
        None
    )]
    #[case::limit_tagged_market(
        OrderType::Limit,
        "100",
        Some("0"),
        NautilusTimeInForce::Gtc,
        Some(r#"{"orderType": "MKT"}"#)
    )]
    #[case::limit_tagged_market_on_close(
        OrderType::Limit,
        "100",
        Some("0"),
        NautilusTimeInForce::Gtc,
        Some(r#"{"orderType": "MOC"}"#)
    )]
    #[case::limit_tagged_no_display_size(
        OrderType::Limit,
        "100",
        None,
        NautilusTimeInForce::Gtc,
        Some(r#"{"displaySize": 0}"#)
    )]
    #[case::shows_a_whole_fraction(
        OrderType::Limit,
        "0.5",
        Some("0.5"),
        NautilusTimeInForce::Gtc,
        None
    )]
    fn test_display_size_left_unset_without_hiding_quantity(
        #[case] order_type: OrderType,
        #[case] quantity: &str,
        #[case] display_qty: Option<&str>,
        #[case] time_in_force: NautilusTimeInForce,
        #[case] tags_json: Option<&str>,
    ) {
        let order =
            create_display_order(order_type, quantity, display_qty, time_in_force, tags_json);
        assert_eq!(order.display_qty(), display_qty.map(Quantity::from));
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("nothing is hidden on the book");

        assert_eq!(ib_order.display_size, IBOrder::default().display_size);
        assert_eq!(ib_order.total_quantity, quantity.parse::<f64>().unwrap());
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
                assert_eq!(condition.time, "20251230 19:30:00 UTC");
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

    // A bracket's exits are OUO children of the entry, which IB already links through the parent
    #[rstest]
    #[case::oco(ContingencyType::Oco, None, "OL-001", 1)]
    #[case::ouo(ContingencyType::Ouo, None, "OL-001", 2)]
    #[case::bracket_exit(ContingencyType::Ouo, Some("O-ENTRY"), "", 0)]
    #[case::oto(ContingencyType::Oto, None, "", 0)]
    fn test_contingency_sets_oca_group(
        #[case] contingency_type: ContingencyType,
        #[case] parent_order_id: Option<&str>,
        #[case] expected_group: &str,
        #[case] expected_type: i32,
    ) {
        let mut builder = OrderTestBuilder::new(OrderType::Limit);
        builder
            .instrument_id(InstrumentId::new(
                NautilusSymbol::from("AAPL"),
                Venue::from("NASDAQ"),
            ))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(100))
            .price(Price::from("150.00"))
            .order_list_id(OrderListId::from("OL-001"))
            .contingency_type(contingency_type)
            .linked_order_ids(vec![ClientOrderId::from("O-OTHER")]);
        if let Some(parent_order_id) = parent_order_id {
            builder.parent_order_id(ClientOrderId::from(parent_order_id));
        }
        let order = builder.build();
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("order transform should succeed");

        assert_eq!(ib_order.oca_group, expected_group);
        assert_eq!(
            ib_order.oca_type,
            ibapi::orders::OcaType::from(expected_type)
        );
    }

    #[rstest]
    fn test_oca_group_tag_overrides_contingency_group() {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::new(
                NautilusSymbol::from("AAPL"),
                Venue::from("NASDAQ"),
            ))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(100))
            .price(Price::from("150.00"))
            .order_list_id(OrderListId::from("OL-001"))
            .contingency_type(ContingencyType::Oco)
            .linked_order_ids(vec![ClientOrderId::from("O-OTHER")])
            .tags(vec![Ustr::from(
                r#"IBOrderTags:{"ocaGroup":"CUSTOM-GROUP","ocaType":3}"#,
            )])
            .build();
        let provider = InteractiveBrokersInstrumentProvider::new(
            InteractiveBrokersInstrumentProviderConfig::default(),
        )
        .unwrap();

        let ib_order = nautilus_order_to_ib_order(&order, &provider, 1, "TEST-001")
            .expect("order transform should succeed");

        assert_eq!(ib_order.oca_group, "CUSTOM-GROUP");
        assert_eq!(ib_order.oca_type, ibapi::orders::OcaType::from(3));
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
    #[case::stop_market(OrderType::StopMarket, None, None, 3)]
    #[case::stop_limit(OrderType::StopLimit, Some(425.25), None, 3)]
    #[case::market_if_touched(OrderType::MarketIfTouched, None, None, 3)]
    #[case::limit_if_touched(OrderType::LimitIfTouched, Some(425.25), None, 3)]
    #[case::tag_override(
        OrderType::StopLimit,
        Some(425.25),
        Some(r#"IBOrderTags:{"triggerMethod":2}"#),
        2
    )]
    fn test_native_stop_and_touched_order_trigger_method(
        #[case] order_type: OrderType,
        #[case] expected_limit: Option<f64>,
        #[case] tag: Option<&str>,
        #[case] expected_method: i32,
    ) {
        let order = OrderTestBuilder::new(order_type)
            .instrument_id(InstrumentId::from("AAPL.XNAS"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(1))
            .price(Price::from("4.2525"))
            .trigger_price(Price::from("4.3025"))
            .trigger_type(TriggerType::DoubleLast)
            .tags(tag.into_iter().map(Ustr::from).collect())
            .build();

        let ib_order = nautilus_order_to_ib_order(&order, &magnified_provider(100), 1, "TEST-001")
            .expect("order transform should succeed");

        assert_eq!(ib_order.limit_price, expected_limit);
        assert_eq!(ib_order.aux_price, Some(430.25));
        assert_eq!(i32::from(ib_order.trigger_method), expected_method);
    }

    #[rstest]
    fn test_tagged_plain_limit_ignores_the_native_trigger(
        #[values(TriggerType::MarkPrice, TriggerType::IndexPrice)] trigger: TriggerType,
    ) {
        let order = OrderTestBuilder::new(OrderType::StopLimit)
            .instrument_id(InstrumentId::from("AAPL.XNAS"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(1))
            .price(Price::from("4.25"))
            .trigger_price(Price::from("4.30"))
            .trigger_type(trigger)
            .tags(vec![Ustr::from(
                r#"IBOrderTags:{"orderType":"LMT","auxPrice":null}"#,
            )])
            .build();
        let ib_order = nautilus_order_to_ib_order(&order, &magnified_provider(100), 1, "TEST-001")
            .expect("the final IB order is a plain limit");

        assert_eq!(
            ib_order.order_type,
            Some(IbOrderType::Limit.ibapi_order_type())
        );
        assert_eq!(ib_order.limit_price, Some(425.0));
        assert_eq!(ib_order.aux_price, None);
        assert_eq!(i32::from(ib_order.trigger_method), 0);
    }

    #[rstest]
    #[case::stop_market(OrderType::StopMarket)]
    #[case::stop_limit(OrderType::StopLimit)]
    #[case::market_if_touched(OrderType::MarketIfTouched)]
    #[case::limit_if_touched(OrderType::LimitIfTouched)]
    #[case::trailing_stop_market(OrderType::TrailingStopMarket)]
    #[case::trailing_stop_limit(OrderType::TrailingStopLimit)]
    fn test_mark_and_index_triggers_require_an_ib_override(
        #[case] order_type: OrderType,
        #[values(TriggerType::MarkPrice, TriggerType::IndexPrice)] trigger: TriggerType,
    ) {
        let mut order = OrderTestBuilder::new(order_type);
        order
            .instrument_id(InstrumentId::from("AAPL.XNAS"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(1))
            .price(Price::from("4.25"))
            .trigger_price(Price::from("4.30"))
            .trigger_type(trigger)
            .trailing_offset(dec!(0.05))
            .limit_offset(dec!(0.01))
            .trailing_offset_type(TrailingOffsetType::Price);
        let provider = magnified_provider(100);
        let error = nautilus_order_to_ib_order(&order.build(), &provider, 1, "TEST-001")
            .expect_err("a native trigger without an IB mapping must fail");
        assert_eq!(
            error.to_string(),
            format!("IB does not support trigger type {trigger}")
        );

        order.tags(vec![Ustr::from(r#"IBOrderTags:{"triggerMethod":0}"#)]);
        let ib_order =
            nautilus_order_to_ib_order(&order.build(), &provider, 1, "TEST-001").unwrap();
        assert_eq!(i32::from(ib_order.trigger_method), 0);
    }

    #[rstest]
    fn test_basis_point_trailing_stop_limit_requires_an_absolute_ib_offset() {
        let mut order = OrderTestBuilder::new(OrderType::TrailingStopLimit);
        order
            .instrument_id(InstrumentId::from("AAPL.XNAS"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(1))
            .limit_offset(dec!(25))
            .trailing_offset(dec!(50))
            .trailing_offset_type(TrailingOffsetType::BasisPoints);
        let provider = magnified_provider(100);
        let error = nautilus_order_to_ib_order(&order.build(), &provider, 1, "TEST-001")
            .expect_err("IB limit offsets require price amounts");
        assert_eq!(
            error.to_string(),
            "IB does not support limit offset type BASIS_POINTS"
        );

        order.tags(vec![Ustr::from(r#"IBOrderTags:{"lmtPriceOffset":1.5}"#)]);
        let ib_order =
            nautilus_order_to_ib_order(&order.build(), &provider, 1, "TEST-001").unwrap();
        assert_eq!(ib_order.limit_price, None);
        assert_eq!(ib_order.limit_price_offset, Some(1.5));
        assert_eq!(ib_order.aux_price, None);
        assert_eq!(ib_order.trailing_percent, Some(0.5));
    }

    #[rstest]
    #[case::native(None, 1.0)]
    #[case::tag_override(Some(r#"IBOrderTags:{"lmtPriceOffset":1.5}"#), 1.5)]
    fn test_magnified_trailing_stop_limit_sends_limit_offset(
        #[case] tag: Option<&str>,
        #[case] expected_offset: f64,
    ) {
        let order = OrderTestBuilder::new(OrderType::TrailingStopLimit)
            .instrument_id(InstrumentId::from("AAPL.XNAS"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(1))
            .limit_offset(dec!(0.01))
            .trailing_offset(dec!(0.05))
            .trailing_offset_type(TrailingOffsetType::Price)
            .tags(tag.into_iter().map(Ustr::from).collect())
            .build();

        let ib_order = nautilus_order_to_ib_order(&order, &magnified_provider(100), 1, "TEST-001")
            .expect("order transform should succeed");

        assert_eq!(ib_order.limit_price, None);
        assert_eq!(ib_order.limit_price_offset, Some(expected_offset));
        assert_eq!(ib_order.aux_price, Some(5.0));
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
