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

use nautilus_core::correctness::CorrectnessError;
use nautilus_model::{
    enums::{OrderSide, OrderType, TrailingOffsetType, TriggerType},
    orders::{Order, OrderAny},
    types::Price,
};
use rust_decimal::{Decimal, RoundingStrategy};
use thiserror::Error;

/// Calculates the new trigger and limit prices for a trailing stop order.
///
/// `trigger_px` is an optional **override** for the trigger price already carried inside
/// `order`.  If `Some(_)`, it takes priority over the value on the order itself, otherwise
/// the function falls back to the value stored on the order.
///
/// `Default`, `BidAsk`, and `LastOrBidAsk` require both `bid` and `ask`.
/// `LastOrBidAsk` evaluates the quote first, then requires `last`.
/// `LastPrice` and `MarkPrice` use `last` as their reference. Other trigger types are unsupported.
///
/// # Returns
/// A tuple with the *newly-set* trigger-price and limit-price (if any).
/// `None` in either position means the respective price did **not** improve.
///
/// # Errors
/// Returns an error if:
/// - the order type, trigger type, or trailing offset type is invalid.
/// - a required bid, ask, or last price is missing.
/// - the calculated price cannot be represented as a [`Price`].
pub fn trailing_stop_calculate(
    price_increment: Price,
    trigger_px: Option<Price>,
    order: &OrderAny,
    bid: Option<Price>,
    ask: Option<Price>,
    last: Option<Price>,
) -> Result<(Option<Price>, Option<Price>), TrailingStopError> {
    let order_side = order.order_side();

    let (trigger_type, trailing_offset, trailing_offset_type, mut limit_price, limit_offset) =
        match order {
            OrderAny::TrailingStopMarket(order) => (
                order.trigger_type,
                order.trailing_offset,
                order.trailing_offset_type,
                None,
                None,
            ),
            OrderAny::TrailingStopLimit(order) => (
                order.trigger_type,
                order.trailing_offset,
                order.trailing_offset_type,
                order.price,
                Some(order.limit_offset),
            ),
            _ => return Err(TrailingStopError::InvalidOrderType(order.order_type())),
        };

    // Seed from the current trigger only (never the activation price): when the trigger has
    // not yet materialized it stays `None` here so the offset candidate below becomes the
    // initial trigger on the first update (matches v1 `TrailingStopCalculator`).
    let mut trigger_price = trigger_px.or(order.trigger_price());

    let maybe_move = |current: &mut Option<Price>,
                      candidate: Price,
                      better: fn(Price, Price) -> bool|
     -> Option<Price> {
        match current {
            Some(p) if better(candidate, *p) => {
                *current = Some(candidate);
                Some(candidate)
            }
            None => {
                *current = Some(candidate);
                Some(candidate)
            }
            _ => None,
        }
    };

    let better_price: fn(Price, Price) -> bool = match order_side {
        OrderSide::Buy => |c, p| c < p,
        OrderSide::Sell => |c, p| c > p,
    };

    let compute = |offset: Decimal, basis: Price| {
        trailing_stop_calculate_with_last(
            price_increment,
            trailing_offset_type,
            order_side,
            offset,
            basis,
        )
    };

    let basis = match trigger_type {
        TriggerType::LastPrice | TriggerType::MarkPrice => {
            last.ok_or(TrailingStopError::MissingLast)?
        }
        TriggerType::Default | TriggerType::BidAsk | TriggerType::LastOrBidAsk => {
            let (bid, ask) = (
                bid.ok_or(TrailingStopError::MissingBid)?,
                ask.ok_or(TrailingStopError::MissingAsk)?,
            );

            match order_side {
                OrderSide::Buy => ask,
                OrderSide::Sell => bid,
            }
        }
        _ => return Err(TrailingStopError::UnsupportedTriggerType(trigger_type)),
    };

    let cand_trigger = compute(trailing_offset, basis)?;
    let mut new_trigger_price = maybe_move(&mut trigger_price, cand_trigger, better_price);
    let mut new_limit_price = None;

    if let Some(limit_offset) = limit_offset {
        let cand_limit = compute(limit_offset, basis)?;
        new_limit_price = maybe_move(&mut limit_price, cand_limit, better_price);
    }

    if trigger_type != TriggerType::LastOrBidAsk {
        return Ok((new_trigger_price, new_limit_price));
    }

    let last = last.ok_or(TrailingStopError::MissingLast)?;
    let cand_trigger = compute(trailing_offset, last)?;
    let updated = maybe_move(&mut trigger_price, cand_trigger, better_price);
    if updated.is_some() {
        new_trigger_price = updated;
    }

    if let Some(limit_offset) = limit_offset {
        let cand_limit = compute(limit_offset, last)?;
        let updated = maybe_move(&mut limit_price, cand_limit, better_price);
        if updated.is_some() {
            new_limit_price = updated;
        }
    }

    Ok((new_trigger_price, new_limit_price))
}

/// Calculates the trailing stop price using the last traded price.
///
/// A [`TrailingOffsetType::BasisPoints`] offset is a share of the magnitude of `last`, so the
/// price stays on the protective side of `last` when `last` is negative.
///
/// # Errors
///
/// Returns an error if the offset type is unsupported or the calculated price cannot be
/// represented as a [`Price`].
pub fn trailing_stop_calculate_with_last(
    price_increment: Price,
    trailing_offset_type: TrailingOffsetType,
    side: OrderSide,
    offset: Decimal,
    last: Price,
) -> Result<Price, TrailingStopError> {
    let last = last.as_decimal();
    let offset = match trailing_offset_type {
        TrailingOffsetType::Price => offset,
        TrailingOffsetType::BasisPoints => last.abs() * offset / Decimal::from(10_000),
        TrailingOffsetType::Ticks => offset * price_increment.as_decimal(),
        _ => {
            return Err(TrailingStopError::UnsupportedOffsetType(
                trailing_offset_type,
            ));
        }
    };

    let price = match side {
        OrderSide::Buy => last + offset,
        OrderSide::Sell => last - offset,
    };

    let rounded = Price::from_decimal_dp(price, price_increment.precision)?;
    let increment_raw = price_increment.raw().abs();

    if increment_raw == 0 || rounded.raw() % increment_raw == 0 {
        return Ok(rounded);
    }

    // The increment is coarser than its precision, such as 0.25: use its nearest multiple
    let increment = price_increment.as_decimal();
    let nearest = price
        .checked_div(increment)
        .and_then(|increments| {
            increments
                .round_dp_with_strategy(0, RoundingStrategy::MidpointNearestEven)
                .checked_mul(increment)
        })
        .unwrap_or(price);

    Price::from_decimal_dp(nearest, price_increment.precision).map_err(Into::into)
}

/// Calculates the trailing stop price using bid and ask prices.
///
/// # Errors
///
/// Returns an error if the offset type is unsupported or the calculated price cannot be
/// represented as a [`Price`].
pub fn trailing_stop_calculate_with_bid_ask(
    price_increment: Price,
    trailing_offset_type: TrailingOffsetType,
    side: OrderSide,
    offset: Decimal,
    bid: Price,
    ask: Price,
) -> Result<Price, TrailingStopError> {
    let basis = match side {
        OrderSide::Buy => ask,
        OrderSide::Sell => bid,
    };

    trailing_stop_calculate_with_last(price_increment, trailing_offset_type, side, offset, basis)
}

/// An error calculating a trailing stop order's trigger or limit price.
#[derive(Debug, PartialEq, Eq, Error)]
pub enum TrailingStopError {
    /// The order is neither a trailing stop market order nor a trailing stop limit order.
    #[error("Invalid `OrderType` {0} for trailing stop calculation")]
    InvalidOrderType(OrderType),
    /// The trigger type has no supported market-price basis.
    #[error("`TriggerType` {0} not currently supported")]
    UnsupportedTriggerType(TriggerType),
    /// The offset type has no supported price calculation.
    #[error("`TrailingOffsetType` {0} not currently supported")]
    UnsupportedOffsetType(TrailingOffsetType),
    /// A `Default`, `BidAsk`, or `LastOrBidAsk` calculation has no `bid` price.
    #[error("Bid required")]
    MissingBid,
    /// A `Default`, `BidAsk`, or `LastOrBidAsk` calculation has no `ask` price.
    #[error("Ask required")]
    MissingAsk,
    /// A `LastPrice`, `MarkPrice`, or `LastOrBidAsk` calculation has no `last` price.
    #[error("Last required")]
    MissingLast,
    /// A calculated price fails validation, with a boxed [`CorrectnessError`] as its source.
    #[error("{0}")]
    InvalidPrice(#[source] Box<CorrectnessError>),
}

impl From<CorrectnessError> for TrailingStopError {
    fn from(source: CorrectnessError) -> Self {
        Self::InvalidPrice(Box::new(source))
    }
}
