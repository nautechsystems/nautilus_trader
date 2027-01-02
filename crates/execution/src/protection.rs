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

use nautilus_core::correctness::CorrectnessError;
use nautilus_model::{
    enums::{OrderSide, OrderType},
    orders::{Order, OrderAny},
    types::{Price, price::PriceRaw},
};
use thiserror::Error;

/// Calculates the protection price for market and stop market orders using best bid or ask price.
///
/// Uses checked fixed-point arithmetic to preserve all stored price units.
///
/// # Returns
/// A calculated protection price at the price increment's precision.
///
/// # Errors
/// Returns an error if:
/// - the order type is invalid.
/// - best bid/ask is not provided when required for the order side.
/// - the calculated price is outside the representable range.
/// - the calculated price has fractional digits beyond the price increment's precision.
pub fn protection_price_calculate(
    price_increment: Price,
    order: &OrderAny,
    protection_points: u32,
    bid: Option<Price>,
    ask: Option<Price>,
) -> Result<Price, ProtectionPriceError> {
    let order_type = order.order_type();
    if !matches!(order_type, OrderType::Market | OrderType::StopMarket) {
        return Err(ProtectionPriceError::InvalidOrderType(order_type));
    }

    let offset = price_increment
        .raw()
        .checked_mul(PriceRaw::from(protection_points))
        .ok_or(ProtectionPriceError::OffsetOverflow)?;

    let raw = match order.order_side() {
        OrderSide::Buy => ask
            .ok_or(ProtectionPriceError::MissingAsk)?
            .raw()
            .checked_add(offset),
        OrderSide::Sell => bid
            .ok_or(ProtectionPriceError::MissingBid)?
            .raw()
            .checked_sub(offset),
    }
    .ok_or(ProtectionPriceError::PriceOverflow)?;

    Ok(Price::from_raw_checked(raw, price_increment.precision)?)
}

/// An error calculating a market or stop market order's protection price.
#[derive(Debug, PartialEq, Eq, Error)]
pub enum ProtectionPriceError {
    /// The order is neither a market order nor a stop market order.
    #[error("Invalid `OrderType` {0} for protection price calculation")]
    InvalidOrderType(OrderType),
    /// A sell order has no bid price.
    #[error("Bid required")]
    MissingBid,
    /// A buy order has no ask price.
    #[error("Ask required")]
    MissingAsk,
    /// Multiplying the price increment by the protection points overflows.
    #[error("Protection offset exceeds raw price bounds")]
    OffsetOverflow,
    /// Applying the protection offset to the quote overflows.
    #[error("Protection price exceeds raw price bounds")]
    PriceOverflow,
    /// The raw price or precision fails validation, with a boxed [`CorrectnessError`] as its source.
    #[error("{0}")]
    InvalidPrice(#[source] Box<CorrectnessError>),
}

impl From<CorrectnessError> for ProtectionPriceError {
    fn from(source: CorrectnessError) -> Self {
        Self::InvalidPrice(Box::new(source))
    }
}
