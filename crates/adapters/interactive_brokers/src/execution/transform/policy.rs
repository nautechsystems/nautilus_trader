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

//! Interactive Brokers order transformation policies.

use ibapi::{
    contracts::SecurityType,
    orders::{Action, OcaType, Order as IBOrder, OrderType, TimeInForce},
};
use nautilus_model::{
    enums::{ContingencyType, OrderSide, OrderType as NautilusOrderType, TrailingOffsetType},
    events::OrderDeniedReason,
    identifiers::InstrumentId,
    orders::{Order as NautilusOrder, any::OrderAny},
    types::Quantity,
};

use super::{
    convert_decimal, convert_display_qty, convert_price, format_ib_datetime,
    trigger_type_to_ib_trigger_method,
};
use crate::providers::instruments::InteractiveBrokersInstrumentProvider;

pub(super) fn apply_expire_time_policy(ib_order: &mut IBOrder, order: &OrderAny) {
    if matches!(ib_order.tif, TimeInForce::GoodTillDate)
        && let Some(expire) = order.expire_time()
    {
        ib_order.good_till_date = format_ib_datetime(expire);
    }
}

// IB links a parent's children itself, so only orders without a parent take an OCA group. The
// order list ID names the group, which every order of the list shares.
pub(super) fn apply_oca_policy(ib_order: &mut IBOrder, order: &OrderAny) {
    if order.parent_order_id().is_some() {
        return;
    }

    let oca_type = match order.contingency_type() {
        Some(ContingencyType::Oco) => OcaType::CancelWithBlock,
        Some(ContingencyType::Ouo) => OcaType::ReduceWithBlock,
        _ => return,
    };

    if let Some(order_list_id) = order.order_list_id() {
        ib_order.oca_group = order_list_id.to_string();
        ib_order.oca_type = oca_type;
    }
}

pub(super) fn apply_quantity_policy(
    ib_order: &mut IBOrder,
    order: &OrderAny,
    instrument_provider: &InteractiveBrokersInstrumentProvider,
) -> anyhow::Result<()> {
    if !order.is_quote_quantity() {
        return deny_hidden_order(ib_order, order.display_qty(), order.quantity());
    }

    if let Some(reason) = quote_quantity_denial(
        order.instrument_id(),
        order.order_side(),
        order.order_type(),
        instrument_provider,
    ) {
        anyhow::bail!(reason);
    }

    // `display_qty` is in the quote currency, like the quantity. A tagged `displaySize` is in the
    // base currency, so no value of it compares with the quantity
    let hides_quantity = order
        .display_qty()
        .is_some_and(|qty| qty < order.quantity())
        || ib_order.display_size.is_some_and(|size| size != 0);

    if hides_quantity && can_rest(ib_order) {
        anyhow::bail!(OrderDeniedReason::unsupported_quote_quantity_with_detail(
            format!(
                "The Interactive Brokers adapter sends no display size with a quote quantity (`cash_qty`); {} must use the base quantity, or drop `display_qty` and the `displaySize` tag",
                order.instrument_id()
            )
        ));
    }

    ib_order.cash_qty = Some(order.quantity().as_f64());
    ib_order.total_quantity = 0.0;

    Ok(())
}

// The other order types fill as market orders or end unfilled, so no size of theirs rests
fn can_rest(ib_order: &IBOrder) -> bool {
    !matches!(
        ib_order.order_type,
        Some(
            OrderType::Market
                | OrderType::MarketOnClose
                | OrderType::Stop
                | OrderType::MarketIfTouched
                | OrderType::TrailingStop
        )
    )
}

// IB reads a display size of 0 as unset and shows the whole order, while Nautilus reads a display
// quantity of 0 as hidden
pub(super) fn deny_hidden_order(
    ib_order: &IBOrder,
    display_qty: Option<Quantity>,
    quantity: Quantity,
) -> anyhow::Result<()> {
    let Some(display_qty) =
        display_qty.filter(|qty| *qty < quantity && convert_display_qty(*qty) == 0)
    else {
        return Ok(());
    };

    // The `hidden` tag hides the whole order, so it needs no display size
    if ib_order.hidden || !can_rest(ib_order) {
        return Ok(());
    }

    anyhow::bail!(OrderDeniedReason::ValidationFailed {
        detail: format!(
            "Interactive Brokers cannot hide an order: a display size of 0 is unset there and shows the whole order; `display_qty` {display_qty} is below one whole unit, so use at least 1, drop `display_qty`, or hide the whole order with the `hidden` order tag"
        )
    })
}

/// Returns why IB refuses a quote quantity on an order, or `None` when it accepts one.
///
/// IB reads `cashQty` in the quote currency on forex pairs and crypto market buy orders, as
/// Nautilus reads a quote quantity, and rejects it on stocks and other crypto orders.
pub(crate) fn quote_quantity_denial(
    instrument_id: InstrumentId,
    side: OrderSide,
    order_type: NautilusOrderType,
    instrument_provider: &InteractiveBrokersInstrumentProvider,
) -> Option<OrderDeniedReason> {
    let accepted = match contract_security_type(instrument_id, instrument_provider) {
        Some(SecurityType::ForexPair) => true,
        Some(SecurityType::Crypto) => {
            side == OrderSide::Buy && order_type == NautilusOrderType::Market
        }
        _ => false,
    };

    (!accepted).then(|| {
        OrderDeniedReason::unsupported_quote_quantity_with_detail(format!(
            "Interactive Brokers only accepts a quote quantity (`cash_qty`) for forex pairs and crypto market buy orders; {instrument_id} must use the base quantity"
        ))
    })
}

/// Denies a crypto order whose time in force or quantity IB refuses. On paper TWS, PAXOS took
/// a crypto buy order only with IOC or Minutes, a market order only with IOC and, for a buy,
/// a cash quantity, and no FOK order.
pub(super) fn apply_crypto_order_policy(
    ib_order: &IBOrder,
    order: &OrderAny,
    instrument_provider: &InteractiveBrokersInstrumentProvider,
) -> anyhow::Result<()> {
    if contract_security_type(order.instrument_id(), instrument_provider)
        != Some(SecurityType::Crypto)
    {
        return Ok(());
    }

    let is_market = ib_order.order_type == Some(OrderType::Market);
    let is_buy = ib_order.action == Action::Buy;
    let tif = ib_order.tif.as_str();
    let detail = if ib_order.tif == TimeInForce::FillOrKill {
        "Interactive Brokers does not accept FOK for crypto orders".to_string()
    } else if is_market && ib_order.tif != TimeInForce::ImmediateOrCancel {
        format!(
            "Interactive Brokers accepts a crypto market order only with IOC; the order has {tif}"
        )
    } else if is_buy && ib_order.tif != TimeInForce::ImmediateOrCancel {
        format!(
            "Interactive Brokers accepts a crypto buy order only with IOC, or with its Minutes time in force, which Nautilus does not have; the order has {tif}"
        )
    } else if is_market && is_buy && ib_order.cash_qty.is_none() {
        "Interactive Brokers requires a quote quantity (`cash_qty`) for a crypto market buy order"
            .to_string()
    } else {
        return Ok(());
    };

    anyhow::bail!(OrderDeniedReason::ValidationFailed { detail })
}

fn contract_security_type(
    instrument_id: InstrumentId,
    instrument_provider: &InteractiveBrokersInstrumentProvider,
) -> Option<SecurityType> {
    instrument_provider
        .resolve_contract_for_instrument(instrument_id)
        .ok()
        .and_then(|contract| contract.security_type)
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

    if ib_order.limit_price.is_none()
        && order.trailing_offset_type() == Some(TrailingOffsetType::Price)
        && let Some(limit_offset) = order.limit_offset()
    {
        ib_order.limit_price_offset = Some(convert_decimal(limit_offset, price_magnifier)?);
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
