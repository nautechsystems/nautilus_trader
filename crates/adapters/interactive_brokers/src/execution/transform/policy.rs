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

//! Interactive Brokers order transformation policies.

use ibapi::orders::{Order as IBOrder, TimeInForce};
use nautilus_model::{
    enums::{OrderSide, OrderType as NautilusOrderType, TrailingOffsetType},
    events::OrderDeniedReason,
    instruments::Instrument,
    orders::{Order as NautilusOrder, any::OrderAny},
};

use super::{
    convert_decimal, convert_display_qty, convert_price, format_ib_datetime,
    trigger_type_to_ib_trigger_method,
};
use crate::{
    common::enums::IbOrderType, providers::instruments::InteractiveBrokersInstrumentProvider,
};

pub(super) fn apply_expire_time_policy(ib_order: &mut IBOrder, order: &OrderAny) {
    if matches!(ib_order.tif, TimeInForce::GoodTillDate)
        && let Some(expire) = order.expire_time()
    {
        ib_order.good_till_date = format_ib_datetime(expire);
    }
}

pub(super) fn apply_quantity_policy(
    ib_order: &mut IBOrder,
    order: &OrderAny,
    instrument_provider: &InteractiveBrokersInstrumentProvider,
) -> anyhow::Result<()> {
    if !order.is_quote_quantity() {
        return Ok(());
    }

    let instrument_id = order.instrument_id();

    if !instrument_provider
        .find(&instrument_id)
        .is_some_and(|instrument| instrument.is_inverse())
    {
        anyhow::bail!(OrderDeniedReason::unsupported_quote_quantity_with_detail(
            format!(
                "Interactive Brokers only accepts a quote quantity (`cash_qty`) for inverse instruments; {instrument_id} must use the base quantity"
            )
        ));
    }

    // IBKR accepts a cash quantity (`cash_qty`) only for BUY orders on these instruments;
    // a SELL must use the base quantity (`total_quantity`)
    if order.order_side() != OrderSide::Buy {
        anyhow::bail!(OrderDeniedReason::unsupported_quote_quantity_with_detail(
            "Interactive Brokers only accepts a quote quantity (`cash_qty`) for BUY orders; \
                 a SELL must use the base quantity"
        ));
    }

    // IBKR rejects a cash quantity on any order type other than MKT with error 10244
    // ("Cash Quantity cannot be used for this order"), so deny it before submission. The final
    // IB type decides: a MARKET order with AT_THE_CLOSE is sent as MOC.
    if ib_order.order_type != IbOrderType::Market.as_str() {
        anyhow::bail!(OrderDeniedReason::unsupported_quote_quantity_with_detail(
            format!(
                "Interactive Brokers only accepts a quote quantity (`cash_qty`) for MARKET orders (IB error 10244 for {} sent as {}); use the base quantity",
                order.order_type(),
                ib_order.order_type
            )
        ));
    }

    ib_order.cash_qty = Some(order.quantity().as_f64());
    ib_order.total_quantity = 0.0;

    Ok(())
}

pub(super) fn apply_trailing_order_policy(
    ib_order: &mut IBOrder,
    order: &OrderAny,
    price_magnifier: i32,
) -> anyhow::Result<()> {
    if !matches!(
        order.order_type(),
        NautilusOrderType::TrailingStopMarket | NautilusOrderType::TrailingStopLimit
    ) {
        return Ok(());
    }

    if let Some(trailing_offset) = order.trailing_offset() {
        match order.trailing_offset_type() {
            Some(TrailingOffsetType::BasisPoints) => {
                let trailing_offset_f64 = convert_decimal(trailing_offset, 1)?;
                ib_order.trailing_percent = Some(trailing_offset_f64 / 100.0);
            }
            Some(TrailingOffsetType::Price) | None => {
                ib_order.aux_price = Some(convert_decimal(trailing_offset, price_magnifier)?);
            }
            Some(other) => anyhow::bail!("`TrailingOffsetType` {other:?} is not supported"),
        }
    }

    if let Some(trigger_price) = order.trigger_price() {
        let converted_trigger = convert_price(trigger_price, price_magnifier);
        ib_order.trail_stop_price = Some(converted_trigger);
        ib_order.trigger_method = order
            .trigger_type()
            .map_or_default(trigger_type_to_ib_trigger_method);
    }

    Ok(())
}

pub(super) fn apply_display_quantity_policy(ib_order: &mut IBOrder, order: &OrderAny) {
    if let Some(display_qty) = order.display_qty().filter(|qty| *qty < order.quantity()) {
        ib_order.display_size = Some(convert_display_qty(display_qty));
    }
}
