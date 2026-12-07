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

//! Order builder for the Polymarket CLOB exchange.
//!
//! Centralizes all order construction logic:
//! - Limit and market order building
//! - Order validation (side, TIF, `quote_quantity`)
//! - EIP-712 signing
//! - Maker/taker amount computation
//!
//! Amounts are converted from human-readable decimals to on-chain base units
//! (pUSD 10^6 / CTF shares 10^6) by truncating to `USDC_DECIMALS` (6) decimal
//! places and extracting the mantissa as an integer.
//!
//! The builder produces signed [`PolymarketOrder`] structs ready for HTTP submission.

use std::sync::atomic::{AtomicU64, Ordering};

use nautilus_core::{UnixNanos, string::secret::SecretString, time::get_atomic_clock_realtime};
use nautilus_model::{
    enums::{OrderSide, OrderType, TimeInForce},
    events::OrderDeniedReason,
    identifiers::{ClientOrderId, VenueOrderId},
    orders::{Order, OrderAny},
    types::Price,
};
use rust_decimal::Decimal;
use ustr::Ustr;

use crate::{
    common::{
        consts::{
            LOT_SIZE_SCALE, POLYMARKET_NAUTILUS_BUILDER_CODE, POLYMARKET_PRICE_PRECISION,
            USDC_DECIMALS,
        },
        enums::{PolymarketOrderSide, PolymarketOrderType, PolymarketSignatureType},
    },
    http::models::PolymarketOrder,
    signing::eip712::{OrderSigner, OrderSigningContext, order_hash_with_context},
};

/// Zero `bytes32` used for the `metadata` field (reserved for future use).
pub const ZERO_BYTES32: &str = "0x0000000000000000000000000000000000000000000000000000000000000000";

// Matches the official Polymarket SDK's minimum accepted GTD horizon.
const GTD_EXPIRATION_BUFFER_SECS: u64 = 180;

/// Builds signed Polymarket orders for submission to the CLOB V2 exchange.
///
/// `last_timestamp_ms` backs a strictly-monotonic millisecond clock so that
/// bursts of submissions landing in the same wall-clock millisecond still
/// produce distinct `timestamp` values (the V2 per-address uniqueness field).
#[derive(Debug)]
pub struct PolymarketOrderBuilder {
    order_signer: OrderSigner,
    signer_address: String,
    maker_address: String,
    signature_type: PolymarketSignatureType,
    last_timestamp_ms: AtomicU64,
}

impl PolymarketOrderBuilder {
    /// Creates a new [`PolymarketOrderBuilder`].
    pub fn new(
        order_signer: OrderSigner,
        signer_address: String,
        maker_address: String,
        signature_type: PolymarketSignatureType,
    ) -> Self {
        Self {
            order_signer,
            signer_address,
            maker_address,
            signature_type,
            last_timestamp_ms: AtomicU64::new(0),
        }
    }

    // Returns a strictly-monotonic millisecond timestamp: the current wall
    // time in ms, or `last_seen + 1` if that would be larger. Thread-safe.
    fn next_timestamp_ms(&self) -> u64 {
        let now_ms = get_atomic_clock_realtime().get_time_ns().as_u64() / 1_000_000;

        loop {
            let prev = self.last_timestamp_ms.load(Ordering::Relaxed);
            let candidate = prev.saturating_add(1).max(now_ms);

            if self
                .last_timestamp_ms
                .compare_exchange_weak(prev, candidate, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return candidate;
            }
        }
    }

    /// Builds and signs a limit order for submission.
    ///
    /// Immediate BUYs spend a cent-denominated maker budget. When `quantity * price` is not an
    /// exact cent amount, the builder truncates that budget to cents and signs the share quantity
    /// derived from it, rounded down to the market amount precision so the order can cross at
    /// the limit price. The signed ratio must remain below the next supported price tick.
    ///
    /// `expiration` is the GTD expiry, or `None` for no expiry. It is serialized as whole Unix
    /// seconds (`"0"` when absent), truncating subsecond precision, and excluded from the signed
    /// hash.
    #[expect(clippy::too_many_arguments)]
    pub fn build_limit_order(
        &self,
        token_id: &str,
        side: PolymarketOrderSide,
        price: Decimal,
        quantity: Decimal,
        order_type: PolymarketOrderType,
        expiration: Option<UnixNanos>,
        neg_risk: bool,
        tick_decimals: u32,
    ) -> anyhow::Result<PolymarketOrder> {
        self.build_limit_order_with_context(
            token_id,
            side,
            price,
            quantity,
            order_type,
            expiration,
            OrderSigningContext::ctf(neg_risk),
            tick_decimals,
            None,
        )
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn build_limit_order_with_context(
        &self,
        token_id: &str,
        side: PolymarketOrderSide,
        price: Decimal,
        quantity: Decimal,
        order_type: PolymarketOrderType,
        expiration: Option<UnixNanos>,
        context: OrderSigningContext,
        tick_decimals: u32,
        client_order_id: Option<ClientOrderId>,
    ) -> anyhow::Result<PolymarketOrder> {
        let (maker_amount, taker_amount) =
            limit_order_maker_taker_amounts(side, price, quantity, order_type, tick_decimals)
                .map_err(anyhow::Error::msg)?;
        self.build_and_sign(
            token_id,
            side,
            maker_amount,
            taker_amount,
            expiration,
            context,
            client_order_id,
        )
    }

    /// Builds and signs a collateral-sized limit BUY for submission.
    ///
    /// `amount` is the pUSD collateral to spend. The signed maker amount is the collateral after
    /// venue-required cent quantization, and the taker amount is the share quantity derived from
    /// that exact signed amount.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn build_limit_order_from_collateral(
        &self,
        token_id: &str,
        price: Decimal,
        amount: Decimal,
        expiration: Option<UnixNanos>,
        context: OrderSigningContext,
        tick_decimals: u32,
        client_order_id: Option<ClientOrderId>,
    ) -> anyhow::Result<PolymarketOrder> {
        anyhow::ensure!(
            price > Decimal::ZERO,
            "Polymarket collateral-sized limit BUY price must be positive"
        );

        let (maker_amount, taker_amount) =
            compute_quote_buy_maker_taker_amounts(price, amount, tick_decimals);
        anyhow::ensure!(
            maker_amount > Decimal::ZERO,
            "Polymarket collateral-sized limit BUY amount {} pUSD truncates to zero at {LOT_SIZE_SCALE} decimal places",
            amount.normalize(),
        );
        anyhow::ensure!(
            taker_amount > Decimal::ZERO,
            "Polymarket collateral-sized limit BUY derives a zero share quantity"
        );
        anyhow::ensure!(
            taker_amount * price == maker_amount,
            "Polymarket collateral-sized limit BUY amount {} pUSD cannot preserve limit price {} after venue quantization",
            amount.normalize(),
            price.normalize(),
        );

        self.build_and_sign(
            token_id,
            PolymarketOrderSide::Buy,
            maker_amount,
            taker_amount,
            expiration,
            context,
            client_order_id,
        )
    }

    /// Builds and signs a market order for submission.
    ///
    /// `amount` semantics differ by side:
    /// - BUY: `amount` is pUSD to spend
    /// - SELL: `amount` is shares to sell
    ///
    /// Market orders never set an expiration.
    pub fn build_market_order(
        &self,
        token_id: &str,
        side: PolymarketOrderSide,
        price: Decimal,
        amount: Decimal,
        neg_risk: bool,
        tick_decimals: u32,
    ) -> anyhow::Result<PolymarketOrder> {
        self.build_market_order_with_context(
            token_id,
            side,
            price,
            amount,
            OrderSigningContext::ctf(neg_risk),
            tick_decimals,
            None,
        )
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn build_market_order_with_context(
        &self,
        token_id: &str,
        side: PolymarketOrderSide,
        price: Decimal,
        amount: Decimal,
        context: OrderSigningContext,
        tick_decimals: u32,
        client_order_id: Option<ClientOrderId>,
    ) -> anyhow::Result<PolymarketOrder> {
        if side == PolymarketOrderSide::Buy && amount.trunc_with_scale(LOT_SIZE_SCALE).is_zero() {
            anyhow::bail!(
                "Polymarket market BUY amount {} pUSD truncates to zero at {LOT_SIZE_SCALE} decimal places",
                amount.normalize(),
            );
        }

        let (maker_amount, taker_amount) =
            compute_market_maker_taker_amounts(price, amount, side, tick_decimals);
        if side == PolymarketOrderSide::Buy {
            validate_buy_price_rounding(price, maker_amount, taker_amount)
                .map_err(anyhow::Error::msg)?;
        }
        self.build_and_sign(
            token_id,
            side,
            maker_amount,
            taker_amount,
            None,
            context,
            client_order_id,
        )
    }

    /// Computes the Polymarket order ID for a signed CLOB V2 order.
    pub fn expected_order_id(
        &self,
        order: &PolymarketOrder,
        neg_risk: bool,
    ) -> anyhow::Result<VenueOrderId> {
        self.expected_order_id_with_context(order, OrderSigningContext::ctf(neg_risk))
    }

    pub(crate) fn expected_order_id_with_context(
        &self,
        order: &PolymarketOrder,
        context: OrderSigningContext,
    ) -> anyhow::Result<VenueOrderId> {
        let hash = order_hash_with_context(order, context)
            .map_err(|e| anyhow::anyhow!("Failed to derive order hash: {e}"))?;
        let order_id = format!("{hash:#x}");
        Ok(VenueOrderId::from(order_id.as_str()))
    }

    /// Validates a limit order before building, returning a denial reason if invalid.
    pub fn validate_limit_order(order: &OrderAny) -> Result<(), OrderDeniedReason> {
        if order.is_reduce_only() {
            return Err(validation_failed(
                "Reduce-only orders not supported on Polymarket",
            ));
        }

        if order.order_type() != OrderType::Limit {
            return Err(OrderDeniedReason::UnsupportedOrderType {
                order_type: order.order_type(),
            });
        }

        if order.is_quote_quantity() && order.order_side() == OrderSide::Sell {
            return Err(OrderDeniedReason::unsupported_quote_quantity());
        }

        let quantity = signed_limit_order_quantity(order.quantity().as_decimal());
        if quantity.is_zero() {
            let denomination = if order.is_quote_quantity() {
                "pUSD"
            } else {
                "shares"
            };
            return Err(validation_failed(format!(
                "Polymarket limit order amount {} {denomination} truncates to zero at {LOT_SIZE_SCALE} decimal places",
                order.quantity(),
            )));
        }

        let price = order
            .price()
            .ok_or_else(|| validation_failed("Limit orders require a price"))?;

        let order_type = PolymarketOrderType::try_from(order.time_in_force())
            .map_err(|_| OrderDeniedReason::UnsupportedTimeInForce(order.time_in_force()))?;

        let side = PolymarketOrderSide::from(order.order_side());

        if order.is_post_only()
            && !matches!(order.time_in_force(), TimeInForce::Gtc | TimeInForce::Gtd)
        {
            return Err(OrderDeniedReason::unsupported_post_only());
        }

        if !order.is_quote_quantity()
            && side == PolymarketOrderSide::Buy
            && matches!(
                order_type,
                PolymarketOrderType::FAK | PolymarketOrderType::FOK
            )
        {
            let notional = quantity * price.as_decimal();
            if notional.trunc_with_scale(LOT_SIZE_SCALE).is_zero() {
                return Err(validation_failed(format!(
                    "Polymarket {order_type} BUY maker amount {} pUSD truncates to zero at {LOT_SIZE_SCALE} decimal places",
                    notional.normalize(),
                )));
            }
        }

        Ok(())
    }

    pub(crate) fn validate_limit_price(
        order: &OrderAny,
        tick_size: Price,
    ) -> Result<(), OrderDeniedReason> {
        let price = order
            .price()
            .ok_or_else(|| validation_failed("Limit orders require a price"))?;
        Self::validate_limit_price_value(price, tick_size)
    }

    pub(crate) fn validate_limit_price_value(
        price: Price,
        tick_size: Price,
    ) -> Result<(), OrderDeniedReason> {
        let tick = tick_size.as_decimal();
        let price_decimal = price.as_decimal();

        validate_price(price_decimal, tick, "Limit order price", &price.to_string())
            .map_err(validation_failed)
    }

    pub(crate) fn validate_limit_expiration(
        order: &OrderAny,
        ts_now: UnixNanos,
    ) -> Result<(), OrderDeniedReason> {
        if order.time_in_force() != TimeInForce::Gtd {
            return Ok(());
        }

        let expire_time = order
            .expire_time()
            .filter(|expire_time| !expire_time.is_zero())
            .ok_or(OrderDeniedReason::MissingExpireTime)?;
        let now_secs = ts_now.as_seconds();
        let expire_secs = expire_time.as_seconds();
        let minimum_expire_secs = now_secs.saturating_add(GTD_EXPIRATION_BUFFER_SECS);

        if expire_secs < minimum_expire_secs {
            return Err(validation_failed(format!(
                "Polymarket GTD expiry must be at least {GTD_EXPIRATION_BUFFER_SECS} seconds in the future"
            )));
        }

        Ok(())
    }

    /// Validates a market order before building, returning a denial reason if invalid.
    pub fn validate_market_order(order: &OrderAny) -> Result<(), OrderDeniedReason> {
        if order.is_reduce_only() {
            return Err(validation_failed(
                "Reduce-only orders not supported on Polymarket",
            ));
        }

        if order.order_type() != OrderType::Market {
            return Err(OrderDeniedReason::UnsupportedOrderType {
                order_type: order.order_type(),
            });
        }

        // BUY market orders must use quote_quantity (amount in pUSD)
        // SELL market orders must NOT use quote_quantity (amount in shares)
        match order.order_side() {
            OrderSide::Buy => {
                if !order.is_quote_quantity() {
                    return Err(validation_failed(
                        "Market BUY orders require quote_quantity=true (amount in pUSD)",
                    ));
                }
            }
            OrderSide::Sell => {
                if order.is_quote_quantity() {
                    return Err(OrderDeniedReason::unsupported_quote_quantity());
                }
            }
        }

        if PolymarketOrderType::from_market_time_in_force(order.time_in_force()).is_err() {
            return Err(OrderDeniedReason::UnsupportedTimeInForce(
                order.time_in_force(),
            ));
        }

        Ok(())
    }

    pub(crate) fn normalize_market_price(
        price: Decimal,
        tick_size: Price,
        tick_decimals: u32,
    ) -> Result<Decimal, String> {
        let tick = tick_size.as_decimal();
        let price = price.trunc_with_scale(tick_decimals);

        validate_price(
            price,
            tick,
            "Derived market price",
            &price.normalize().to_string(),
        )?;

        Ok(price)
    }

    #[expect(clippy::too_many_arguments)]
    fn build_and_sign(
        &self,
        token_id: &str,
        side: PolymarketOrderSide,
        maker_amount: Decimal,
        taker_amount: Decimal,
        expiration: Option<UnixNanos>,
        context: OrderSigningContext,
        client_order_id: Option<ClientOrderId>,
    ) -> anyhow::Result<PolymarketOrder> {
        let salt = generate_salt();
        let timestamp_ms = self.next_timestamp_ms();

        let mut poly_order = PolymarketOrder {
            salt,
            maker: self.maker_address.clone(),
            signer: self.order_signer_address(),
            token_id: Ustr::from(token_id),
            maker_amount,
            taker_amount,
            side,
            signature_type: self.signature_type,
            expiration: expiration.map_or(0, |time| time.as_seconds()).to_string(),
            timestamp: timestamp_ms.to_string(),
            metadata: ZERO_BYTES32.to_string(),
            builder: POLYMARKET_NAUTILUS_BUILDER_CODE.to_string(),
            signature: SecretString::default(),
        };

        log::debug!(target: "PolymarketOrderTiming",
            client_order_id = client_order_id.as_ref().map(ClientOrderId::as_str),
            order_nonce = poly_order.timestamp.as_str(), order_salt = salt;
            "Order built"
        );
        let signature = self
            .order_signer
            .sign_order_with_context(&poly_order, context)
            .map_err(|e| anyhow::anyhow!("EIP-712 signing failed: {e}"))?;
        poly_order.signature = SecretString::from(signature);

        log::debug!(target: "PolymarketOrderTiming",
            order_nonce = poly_order.timestamp.as_str(), order_salt = salt;
            "Order signed"
        );

        Ok(poly_order)
    }

    fn order_signer_address(&self) -> String {
        match self.signature_type {
            PolymarketSignatureType::Poly1271 => self.maker_address.clone(),
            _ => self.signer_address.clone(),
        }
    }
}

fn validation_failed(detail: impl Into<String>) -> OrderDeniedReason {
    OrderDeniedReason::ValidationFailed {
        detail: detail.into(),
    }
}

fn validate_price(
    price: Decimal,
    tick: Decimal,
    label: &str,
    price_display: &str,
) -> Result<(), String> {
    let tick = tick.normalize();
    let max_price = Decimal::ONE - tick;

    if price < tick || price > max_price {
        return Err(format!(
            "{label} {price_display} outside Polymarket range [{tick}, {max_price}]"
        ));
    }

    if price % tick != Decimal::ZERO {
        return Err(format!(
            "{label} {price_display} does not conform to Polymarket tick size {tick}"
        ));
    }

    Ok(())
}

fn to_fixed_decimal(d: Decimal) -> Decimal {
    let mantissa = d.normalize().trunc_with_scale(USDC_DECIMALS).mantissa();
    Decimal::from(mantissa)
}

/// Returns the share quantity encoded into a signed limit order.
pub(crate) fn signed_limit_order_quantity(quantity: Decimal) -> Decimal {
    quantity.trunc_with_scale(LOT_SIZE_SCALE)
}

/// Returns the human share quantity [`PolymarketOrderBuilder::build_limit_order`] would sign.
///
/// # Errors
///
/// Returns an error if an immediate buy cannot derive safe signed amounts.
pub(crate) fn posted_limit_share_quantity(
    side: PolymarketOrderSide,
    price: Decimal,
    quantity: Decimal,
    order_type: PolymarketOrderType,
    tick_decimals: u32,
) -> Result<Decimal, String> {
    let (maker_amount, taker_amount) =
        limit_order_maker_taker_amounts(side, price, quantity, order_type, tick_decimals)?;
    Ok(signed_base_quantity(maker_amount, taker_amount, side))
}

/// Signs an immediate base-sized BUY as a cent budget plus derived shares.
///
/// Polymarket treats `FAK` and `FOK` as market orders: the direct maker amount is limited to
/// two decimal places, and the computed share amount uses the market amount precision. Rounding
/// the derived shares down allows matching at the limit, provided no higher price tick is reachable.
fn immediate_buy_maker_taker_amounts(
    price: Decimal,
    quantity: Decimal,
    order_type: PolymarketOrderType,
    tick_decimals: u32,
) -> Result<(Decimal, Decimal), String> {
    let quantity = signed_limit_order_quantity(quantity);
    let notional = quantity * price;
    let maker_amount = notional.trunc_with_scale(LOT_SIZE_SCALE);
    if maker_amount.is_zero() {
        return Err(format!(
            "Polymarket {order_type} BUY maker amount {} pUSD truncates to zero at {LOT_SIZE_SCALE} decimal places",
            notional.normalize(),
        ));
    }

    let (maker_amount, taker_amount) =
        compute_quote_buy_maker_taker_amounts(price, maker_amount, tick_decimals);
    validate_buy_price_rounding(price, maker_amount, taker_amount)?;

    Ok((maker_amount, taker_amount))
}

/// Validates a BUY's signed base-unit amounts against the next supported price tick.
fn validate_buy_price_rounding(
    price: Decimal,
    maker_amount: Decimal,
    taker_amount: Decimal,
) -> Result<(), String> {
    if maker_amount <= Decimal::ZERO || taker_amount <= Decimal::ZERO {
        return Err("Polymarket BUY requires positive signed maker and taker amounts".to_string());
    }

    // Use the finest supported tick even when cached instrument metadata has a coarser tick,
    // so a tick-size refinement cannot let the order match above the requested limit.
    let next_price = price + Decimal::new(1, u32::from(POLYMARKET_PRICE_PRECISION));
    if maker_amount >= taker_amount * next_price {
        return Err(format!(
            "Polymarket BUY signed amounts can match above limit price {} after venue quantization",
            price.normalize(),
        ));
    }

    Ok(())
}

/// Builds the maker/taker amounts for a Polymarket CLOB limit order.
///
/// The CLOB enforces precision constraints on both amounts:
/// - Direct amounts (quantity passed through): max `LOT_SIZE_SCALE` (2) decimal places
/// - Computed amounts (quantity * price): max `tick_decimals + LOT_SIZE_SCALE` decimal places
///
/// For BUY: paying pUSD (maker, computed) to receive CTF shares (taker, direct)
/// For SELL: paying CTF shares (maker, direct) to receive pUSD (taker, computed)
pub fn compute_maker_taker_amounts(
    price: Decimal,
    quantity: Decimal,
    side: PolymarketOrderSide,
    tick_decimals: u32,
) -> (Decimal, Decimal) {
    let precision = tick_decimals + LOT_SIZE_SCALE;
    let qty = signed_limit_order_quantity(quantity);

    match side {
        PolymarketOrderSide::Buy => {
            let maker_amount = to_fixed_decimal((qty * price).trunc_with_scale(precision));
            let taker_amount = to_fixed_decimal(qty);
            (maker_amount, taker_amount)
        }
        PolymarketOrderSide::Sell => {
            let maker_amount = to_fixed_decimal(qty);
            let taker_amount = to_fixed_decimal((qty * price).trunc_with_scale(precision));
            (maker_amount, taker_amount)
        }
    }
}

fn limit_order_maker_taker_amounts(
    side: PolymarketOrderSide,
    price: Decimal,
    quantity: Decimal,
    order_type: PolymarketOrderType,
    tick_decimals: u32,
) -> Result<(Decimal, Decimal), String> {
    if side == PolymarketOrderSide::Buy
        && matches!(
            order_type,
            PolymarketOrderType::FAK | PolymarketOrderType::FOK
        )
    {
        immediate_buy_maker_taker_amounts(price, quantity, order_type, tick_decimals)
    } else {
        Ok(compute_maker_taker_amounts(
            price,
            quantity,
            side,
            tick_decimals,
        ))
    }
}

pub(super) fn signed_base_quantity(
    maker_amount: Decimal,
    taker_amount: Decimal,
    side: PolymarketOrderSide,
) -> Decimal {
    let share_scale = Decimal::from(1_000_000_u32);
    match side {
        PolymarketOrderSide::Buy => taker_amount / share_scale,
        PolymarketOrderSide::Sell => maker_amount / share_scale,
    }
}

/// Builds maker/taker amounts for a Polymarket market order.
///
/// Same precision constraints as limit orders. The direct amount is truncated to
/// `LOT_SIZE_SCALE` decimal places before conversion (market order amounts like
/// position sizes from fills may have more decimal places than the CLOB allows).
///
/// Unlike limit orders where quantity always means shares, market order semantics differ by side:
/// - BUY: `amount` is pUSD to spend, compute shares received
/// - SELL: `amount` is shares to sell, compute pUSD received
pub fn compute_market_maker_taker_amounts(
    price: Decimal,
    amount: Decimal,
    side: PolymarketOrderSide,
    tick_decimals: u32,
) -> (Decimal, Decimal) {
    match side {
        PolymarketOrderSide::Buy => {
            compute_quote_buy_maker_taker_amounts(price, amount, tick_decimals)
        }
        PolymarketOrderSide::Sell => {
            compute_maker_taker_amounts(price, amount, side, tick_decimals)
        }
    }
}

fn compute_quote_buy_maker_taker_amounts(
    price: Decimal,
    amount: Decimal,
    tick_decimals: u32,
) -> (Decimal, Decimal) {
    let precision = tick_decimals + LOT_SIZE_SCALE;
    let maker_amount = amount.trunc_with_scale(LOT_SIZE_SCALE);
    let taker_amount = (maker_amount / price).trunc_with_scale(precision);
    (
        to_fixed_decimal(maker_amount),
        to_fixed_decimal(taker_amount),
    )
}

/// Generates a random salt for order construction.
///
/// UUID v4 always produces 16 bytes, so converting the 8-byte slice cannot panic.
#[allow(
    clippy::missing_panics_doc,
    reason = "a UUID always contains enough bytes for the 8-byte slice"
)]
pub fn generate_salt() -> u64 {
    let bytes = uuid::Uuid::new_v4().into_bytes();
    u64::from_le_bytes(bytes[..8].try_into().unwrap()) & ((1_u64 << 53) - 1)
}

#[cfg(test)]
mod tests {
    use nautilus_core::UUID4;
    use nautilus_model::{
        enums::{OrderSide, OrderType, TimeInForce},
        identifiers::{ClientOrderId, InstrumentId, StrategyId, TraderId},
        orders::{LimitOrder, MarketOrder, OrderAny},
        types::{Price, Quantity},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::{
        common::{credential::EvmPrivateKey, enums::PolymarketOrderSide},
        execution::parse::adjust_market_buy_amount,
        signing::eip712::OrderSigner,
    };

    fn make_limit(
        reduce_only: bool,
        quote_quantity: bool,
        post_only: bool,
        tif: TimeInForce,
    ) -> OrderAny {
        make_limit_at_price(
            reduce_only,
            quote_quantity,
            post_only,
            tif,
            Price::from("0.50"),
        )
    }

    fn make_limit_at_price(
        reduce_only: bool,
        quote_quantity: bool,
        post_only: bool,
        tif: TimeInForce,
        price: Price,
    ) -> OrderAny {
        make_limit_with_quantity(
            OrderSide::Buy,
            Quantity::from("10"),
            reduce_only,
            quote_quantity,
            post_only,
            tif,
            price,
        )
    }

    fn make_limit_with_quantity(
        side: OrderSide,
        quantity: Quantity,
        reduce_only: bool,
        quote_quantity: bool,
        post_only: bool,
        tif: TimeInForce,
        price: Price,
    ) -> OrderAny {
        let expire_time = if tif == TimeInForce::Gtd {
            Some(UnixNanos::from(2_000_000_000_000_000_000_u64))
        } else {
            None
        };
        OrderAny::Limit(LimitOrder::new(
            TraderId::from("TESTER-001"),
            StrategyId::from("S-001"),
            InstrumentId::from("TEST.POLYMARKET"),
            ClientOrderId::from("O-001"),
            side,
            quantity,
            price,
            tif,
            expire_time,
            post_only,
            reduce_only,
            quote_quantity,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
        ))
    }

    fn with_expire_time(mut order: OrderAny, expire_time: Option<UnixNanos>) -> OrderAny {
        let OrderAny::Limit(limit) = &mut order else {
            unreachable!("test order is limit")
        };
        limit.expire_time = expire_time;
        order
    }

    fn make_market(side: OrderSide, quote_quantity: bool) -> OrderAny {
        OrderAny::Market(MarketOrder::new(
            TraderId::from("TESTER-001"),
            StrategyId::from("S-001"),
            InstrumentId::from("TEST.POLYMARKET"),
            ClientOrderId::from("O-001"),
            side,
            Quantity::from("10"),
            TimeInForce::Ioc,
            UUID4::new(),
            UnixNanos::default(),
            false,
            quote_quantity,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ))
    }

    #[rstest]
    fn test_validate_limit_order_valid() {
        let order = make_limit(false, false, false, TimeInForce::Gtc);
        assert!(PolymarketOrderBuilder::validate_limit_order(&order).is_ok());
    }

    #[rstest]
    #[case("0.000", "0.001", "0.001", "0.999")]
    #[case("1.000", "0.001", "0.001", "0.999")]
    #[case("0.0000", "0.0001", "0.0001", "0.9999")]
    #[case("1.0000", "0.0001", "0.0001", "0.9999")]
    fn test_validate_limit_order_price_out_of_range_denied(
        #[case] price: &str,
        #[case] tick_size: &str,
        #[case] min_price: &str,
        #[case] max_price: &str,
    ) {
        let order = make_limit_at_price(false, false, false, TimeInForce::Gtc, Price::from(price));
        let err = PolymarketOrderBuilder::validate_limit_price(&order, Price::from(tick_size))
            .unwrap_err();
        assert_eq!(
            err,
            OrderDeniedReason::ValidationFailed {
                detail: format!(
                    "Limit order price {price} outside Polymarket range [{min_price}, {max_price}]"
                ),
            }
        );
    }

    #[rstest]
    #[case("0.001", "0.001")]
    #[case("0.999", "0.001")]
    #[case("0.0001", "0.0001")]
    #[case("0.9999", "0.0001")]
    #[case("0.005", "0.005")]
    #[case("0.995", "0.005")]
    #[case("0.0025", "0.0025")]
    #[case("0.9975", "0.0025")]
    fn test_validate_limit_order_price_boundary_allowed(
        #[case] price: &str,
        #[case] tick_size: &str,
    ) {
        let order = make_limit_at_price(false, false, false, TimeInForce::Gtc, Price::from(price));
        assert!(
            PolymarketOrderBuilder::validate_limit_price(&order, Price::from(tick_size)).is_ok()
        );
    }

    #[rstest]
    #[case("0.505", "0.005")]
    #[case("0.5025", "0.0025")]
    fn test_validate_limit_order_price_aligned_allowed(
        #[case] price: &str,
        #[case] tick_size: &str,
    ) {
        let order = make_limit_at_price(false, false, false, TimeInForce::Gtc, Price::from(price));
        assert!(
            PolymarketOrderBuilder::validate_limit_price(&order, Price::from(tick_size)).is_ok()
        );
    }

    #[rstest]
    #[case("0.501", "0.005")]
    #[case("0.501", "0.0025")]
    fn test_validate_limit_order_price_misaligned_denied(
        #[case] price: &str,
        #[case] tick_size: &str,
    ) {
        let order = make_limit_at_price(false, false, false, TimeInForce::Gtc, Price::from(price));
        let error = PolymarketOrderBuilder::validate_limit_price(&order, Price::from(tick_size))
            .unwrap_err();
        assert_eq!(
            error,
            OrderDeniedReason::ValidationFailed {
                detail: format!(
                    "Limit order price {price} does not conform to Polymarket tick size {tick_size}"
                ),
            }
        );
    }

    #[rstest]
    #[case::half_cent("0.5059", "0.005", 3, dec!(0.505))]
    #[case::half_cent_p4("0.5059", "0.0050", 3, dec!(0.505))]
    #[case::quarter_cent("0.50259", "0.0025", 4, dec!(0.5025))]
    fn test_normalize_market_price(
        #[case] price: &str,
        #[case] tick_size: &str,
        #[case] tick_decimals: u32,
        #[case] expected: Decimal,
    ) {
        let normalized = PolymarketOrderBuilder::normalize_market_price(
            price.parse::<Decimal>().unwrap(),
            Price::from(tick_size),
            tick_decimals,
        )
        .unwrap();

        assert_eq!(normalized, expected);
    }

    #[rstest]
    #[case::below_range(
        "0.0049",
        "0.005",
        "Derived market price 0.004 outside Polymarket range [0.005, 0.995]"
    )]
    #[case::above_range(
        "1.0000",
        "0.0025",
        "Derived market price 1 outside Polymarket range [0.0025, 0.9975]"
    )]
    #[case::off_half_cent(
        "0.5019",
        "0.005",
        "Derived market price 0.501 does not conform to Polymarket tick size 0.005"
    )]
    #[case::off_quarter_cent(
        "0.50129",
        "0.0025",
        "Derived market price 0.5012 does not conform to Polymarket tick size 0.0025"
    )]
    fn test_normalize_market_price_denied(
        #[case] price: &str,
        #[case] tick_size: &str,
        #[case] expected: &str,
    ) {
        let tick_size = Price::from(tick_size);
        let error = PolymarketOrderBuilder::normalize_market_price(
            price.parse().unwrap(),
            tick_size,
            u32::from(tick_size.precision),
        )
        .unwrap_err();

        assert_eq!(error, expected);
    }

    #[rstest]
    #[case::below(
        1_700_000_179_999_999_999,
        Some("Polymarket GTD expiry must be at least 180 seconds in the future")
    )]
    #[case::equal(1_700_000_180_000_000_000, None)]
    #[case::above(1_700_000_181_000_000_000, None)]
    fn test_validate_limit_expiration_boundary(
        #[case] expire_ns: u64,
        #[case] expected_error: Option<&str>,
    ) {
        let order = with_expire_time(
            make_limit(false, false, false, TimeInForce::Gtd),
            Some(UnixNanos::from(expire_ns)),
        );
        let ts_now = UnixNanos::from(1_700_000_000_900_000_000_u64);

        let result = PolymarketOrderBuilder::validate_limit_expiration(&order, ts_now);

        assert_eq!(
            result.err().map(|reason| reason.to_string()),
            expected_error.map(|detail| OrderDeniedReason::ValidationFailed {
                detail: detail.to_string(),
            }
            .to_string())
        );
    }

    #[rstest]
    #[case::missing(None)]
    #[case::zero(Some(UnixNanos::default()))]
    fn test_validate_limit_expiration_requires_non_zero_expiry(
        #[case] expire_time: Option<UnixNanos>,
    ) {
        let order = with_expire_time(
            make_limit(false, false, false, TimeInForce::Gtd),
            expire_time,
        );

        let error = PolymarketOrderBuilder::validate_limit_expiration(
            &order,
            UnixNanos::from(1_700_000_000_900_000_000_u64),
        )
        .unwrap_err();

        assert_eq!(error, OrderDeniedReason::MissingExpireTime);
    }

    #[rstest]
    fn test_validate_limit_order_reduce_only_denied() {
        let order = make_limit(true, false, false, TimeInForce::Gtc);
        let err = PolymarketOrderBuilder::validate_limit_order(&order).unwrap_err();
        assert!(err.to_string().contains("Reduce-only"));
    }

    #[rstest]
    fn test_validate_limit_order_quote_quantity_buy_allowed() {
        let order = make_limit(false, true, false, TimeInForce::Gtc);
        assert!(PolymarketOrderBuilder::validate_limit_order(&order).is_ok());
    }

    #[rstest]
    fn test_validate_limit_order_quote_quantity_sell_denied() {
        let order = make_limit_with_quantity(
            OrderSide::Sell,
            Quantity::from("10"),
            false,
            true,
            false,
            TimeInForce::Gtc,
            Price::from("0.50"),
        );
        let err = PolymarketOrderBuilder::validate_limit_order(&order).unwrap_err();
        assert_eq!(err, OrderDeniedReason::unsupported_quote_quantity());
    }

    #[rstest]
    #[case::base(false, "shares")]
    #[case::collateral(true, "pUSD")]
    fn test_validate_limit_order_denies_quantity_below_signing_minimum(
        #[case] quote_quantity: bool,
        #[case] denomination: &str,
    ) {
        let order = make_limit_with_quantity(
            OrderSide::Buy,
            Quantity::from("0.009"),
            false,
            quote_quantity,
            false,
            TimeInForce::Gtc,
            Price::from("0.50"),
        );

        let err = PolymarketOrderBuilder::validate_limit_order(&order).unwrap_err();

        assert_eq!(
            err,
            validation_failed(format!(
                "Polymarket limit order amount 0.009 {denomination} truncates to zero at 2 decimal places"
            ))
        );
    }

    #[rstest]
    fn test_validate_limit_order_post_only_ioc_denied() {
        let order = make_limit(false, false, true, TimeInForce::Ioc);
        let err = PolymarketOrderBuilder::validate_limit_order(&order).unwrap_err();
        assert_eq!(err, OrderDeniedReason::unsupported_post_only());
    }

    #[rstest]
    fn test_validate_limit_order_post_only_gtc_allowed() {
        let order = make_limit(false, false, true, TimeInForce::Gtc);
        assert!(PolymarketOrderBuilder::validate_limit_order(&order).is_ok());
    }

    #[rstest]
    fn test_validate_market_order_buy_with_quote_qty() {
        let order = make_market(OrderSide::Buy, true);
        assert!(PolymarketOrderBuilder::validate_market_order(&order).is_ok());
    }

    #[rstest]
    fn test_validate_market_order_buy_without_quote_qty_denied() {
        let order = make_market(OrderSide::Buy, false);
        let err = PolymarketOrderBuilder::validate_market_order(&order).unwrap_err();
        assert!(err.to_string().contains("quote_quantity=true"));
    }

    #[rstest]
    fn test_validate_market_order_sell_without_quote_qty() {
        let order = make_market(OrderSide::Sell, false);
        assert!(PolymarketOrderBuilder::validate_market_order(&order).is_ok());
    }

    #[rstest]
    fn test_validate_market_order_sell_with_quote_qty_denied() {
        let order = make_market(OrderSide::Sell, true);
        let err = PolymarketOrderBuilder::validate_market_order(&order).unwrap_err();
        assert_eq!(err, OrderDeniedReason::unsupported_quote_quantity());
    }

    #[rstest]
    fn test_validate_market_order_wrong_type_denied() {
        // Passing a limit order to validate_market_order should fail with type mismatch
        let limit = make_limit(false, false, false, TimeInForce::Gtc);
        let err = PolymarketOrderBuilder::validate_market_order(&limit).unwrap_err();
        assert_eq!(
            err,
            OrderDeniedReason::UnsupportedOrderType {
                order_type: OrderType::Limit,
            }
        );
    }

    fn make_test_builder() -> PolymarketOrderBuilder {
        let pk = EvmPrivateKey::new(
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        )
        .unwrap();
        let signer = OrderSigner::new(&pk).unwrap();
        let addr = format!("{:#x}", signer.address());
        PolymarketOrderBuilder::new(signer, addr.clone(), addr, PolymarketSignatureType::Eoa)
    }

    #[rstest]
    fn test_next_timestamp_ms_is_strictly_monotonic() {
        let builder = make_test_builder();
        let mut prev = builder.next_timestamp_ms();
        for _ in 0..1_000 {
            let next = builder.next_timestamp_ms();
            assert!(
                next > prev,
                "timestamp not strictly monotonic: {prev} >= {next}"
            );
            prev = next;
        }
    }

    #[rstest]
    fn test_build_orders_produce_unique_timestamps() {
        let builder = make_test_builder();
        let mut timestamps = ahash::AHashSet::new();

        for _ in 0..50 {
            let order = builder
                .build_limit_order(
                    "71321045679252212594626385532706912750332728571942532289631379312455583992563",
                    PolymarketOrderSide::Buy,
                    dec!(0.50),
                    dec!(10),
                    PolymarketOrderType::GTC,
                    None,
                    false,
                    2,
                )
                .unwrap();
            assert!(
                timestamps.insert(order.timestamp.clone()),
                "duplicate timestamp {} in burst",
                order.timestamp,
            );
        }
    }

    #[rstest]
    fn test_built_order_carries_nautilus_builder_code() {
        let builder = make_test_builder();
        let order = builder
            .build_limit_order(
                "71321045679252212594626385532706912750332728571942532289631379312455583992563",
                PolymarketOrderSide::Buy,
                dec!(0.50),
                dec!(10),
                PolymarketOrderType::GTC,
                None,
                false,
                2,
            )
            .unwrap();
        assert_eq!(order.builder, POLYMARKET_NAUTILUS_BUILDER_CODE);
    }

    #[rstest]
    fn test_poly_1271_order_uses_deposit_wallet_as_signer() {
        let pk = EvmPrivateKey::new(
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        )
        .unwrap();
        let signer = OrderSigner::new(&pk).unwrap();
        let signer_address = format!("{:#x}", signer.address());
        let deposit_wallet = "0x1111111111111111111111111111111111111111".to_string();
        let builder = PolymarketOrderBuilder::new(
            signer,
            signer_address,
            deposit_wallet.clone(),
            PolymarketSignatureType::Poly1271,
        );

        let order = builder
            .build_limit_order(
                "71321045679252212594626385532706912750332728571942532289631379312455583992563",
                PolymarketOrderSide::Buy,
                dec!(0.50),
                dec!(10),
                PolymarketOrderType::GTC,
                None,
                false,
                2,
            )
            .unwrap();

        assert_eq!(order.maker, deposit_wallet);
        assert_eq!(order.signer, deposit_wallet);
        assert_eq!(order.signature_type, PolymarketSignatureType::Poly1271);
        assert_eq!(order.signature.expose_secret().len(), 636);
    }

    #[rstest]
    #[case::none(None, "0")]
    #[case::zero(Some(UnixNanos::from(0_u64)), "0")]
    #[case::one_second(Some(UnixNanos::from_seconds(1)), "1")]
    #[case::subsecond_truncates(Some(UnixNanos::from(1_500_000_000_u64)), "1")]
    #[case::typical(Some(UnixNanos::from_seconds(1_735_689_600)), "1735689600")]
    #[case::maximum(Some(UnixNanos::from(u64::MAX)), "18446744073")]
    fn test_build_limit_order_expiration(
        #[values("v1", "v2")] version: &str,
        #[case] expiration: Option<UnixNanos>,
        #[case] expected: &str,
    ) {
        let builder = make_test_builder();
        let context = OrderSigningContext::new(Some(version), false).unwrap();
        let token_id =
            "71321045679252212594626385532706912750332728571942532289631379312455583992563";
        let order = builder
            .build_limit_order_with_context(
                token_id,
                PolymarketOrderSide::Buy,
                dec!(0.50),
                dec!(10),
                PolymarketOrderType::GTD,
                expiration,
                context,
                2,
                None,
            )
            .unwrap();
        let collateral_order = builder
            .build_limit_order_from_collateral(
                token_id,
                dec!(0.50),
                dec!(5),
                expiration,
                context,
                2,
                None,
            )
            .unwrap();

        assert_eq!(order.expiration, expected);
        assert_eq!(collateral_order.expiration, expected);
    }

    #[rstest]
    fn test_build_limit_order_amount_matrix(
        #[values(1, 2, 3, 4)] tick_decimals: u32,
        #[values(PolymarketOrderSide::Buy, PolymarketOrderSide::Sell)] side: PolymarketOrderSide,
        #[values(
            PolymarketOrderType::GTC,
            PolymarketOrderType::GTD,
            PolymarketOrderType::FAK,
            PolymarketOrderType::FOK
        )]
        order_type: PolymarketOrderType,
    ) {
        let (price, quantity, notional) = match tick_decimals {
            1 => (dec!(0.5), dec!(10), dec!(5_000_000)),
            2 => (dec!(0.56), dec!(10), dec!(5_600_000)),
            3 => (dec!(0.961), dec!(10), dec!(9_610_000)),
            4 => (dec!(0.9612), dec!(25), dec!(24_030_000)),
            _ => unreachable!(),
        };
        let quantity_amount = to_fixed_decimal(quantity);

        let expiration = if order_type == PolymarketOrderType::GTD {
            Some(UnixNanos::from_seconds(1_735_689_600))
        } else {
            None
        };
        let builder = make_test_builder();

        let order = builder
            .build_limit_order(
                "71321045679252212594626385532706912750332728571942532289631379312455583992563",
                side,
                price,
                quantity,
                order_type,
                expiration,
                false,
                tick_decimals,
            )
            .unwrap();

        let expected = match side {
            PolymarketOrderSide::Buy => (notional, quantity_amount),
            PolymarketOrderSide::Sell => (quantity_amount, notional),
        };
        assert_eq!((order.maker_amount, order.taker_amount), expected);
    }

    #[rstest]
    #[case::cent_tick(dec!(0.56), dec!(10.089), 2, dec!(10_080_000), dec!(18_000_000))]
    #[case::half_cent_tick(
        dec!(0.505),
        dec!(10.109),
        3,
        dec!(10_100_000),
        dec!(20_000_000)
    )]
    #[case::quarter_cent_tick(
        dec!(0.5025),
        dec!(10.059),
        4,
        dec!(10_050_000),
        dec!(20_000_000)
    )]
    #[case::minimum_order_size(dec!(0.99), dec!(4.959), 2, dec!(4_950_000), dec!(5_000_000))]
    fn test_build_collateral_limit_buy_amounts(
        #[case] price: Decimal,
        #[case] amount: Decimal,
        #[case] tick_decimals: u32,
        #[case] expected_maker: Decimal,
        #[case] expected_taker: Decimal,
    ) {
        let builder = make_test_builder();

        let order = builder
            .build_limit_order_from_collateral(
                "71321045679252212594626385532706912750332728571942532289631379312455583992563",
                price,
                amount,
                None,
                OrderSigningContext::ctf(false),
                tick_decimals,
                None,
            )
            .unwrap();

        assert_eq!(order.side, PolymarketOrderSide::Buy);
        assert_eq!(order.maker_amount, expected_maker);
        assert_eq!(order.taker_amount, expected_taker);
    }

    #[rstest]
    #[case::zero_after_quantization(dec!(0.50), dec!(0.009), 2, "amount 0.009 pUSD truncates to zero")]
    #[case::zero_price(dec!(0), dec!(1), 2, "price must be positive")]
    #[case::inexact_signed_price(
        dec!(0.989),
        dec!(5),
        3,
        "amount 5 pUSD cannot preserve limit price 0.989 after venue quantization"
    )]
    fn test_build_collateral_limit_buy_denies_invalid_amounts(
        #[case] price: Decimal,
        #[case] amount: Decimal,
        #[case] tick_decimals: u32,
        #[case] expected_error: &str,
    ) {
        let builder = make_test_builder();

        let error = builder
            .build_limit_order_from_collateral(
                "71321045679252212594626385532706912750332728571942532289631379312455583992563",
                price,
                amount,
                None,
                OrderSigningContext::ctf(false),
                tick_decimals,
                None,
            )
            .unwrap_err();

        assert!(
            error.to_string().contains(expected_error),
            "unexpected error: {error}"
        );
    }

    #[rstest]
    #[case::tick_tenth(1, dec!(0.5), dec!(1.01), dec!(500_000), dec!(1_000_000))]
    #[case::tick_hundredth(2, dec!(0.56), dec!(1.01), dec!(560_000), dec!(1_000_000))]
    #[case::tick_thousandth(3, dec!(0.961), dec!(5), dec!(4_800_000), dec!(4_994_790))]
    #[case::tick_ten_thousandth(4, dec!(0.9612), dec!(5), dec!(4_800_000), dec!(4_993_757))]
    #[case::live_aggressive(3, dec!(0.227), dec!(5), dec!(1_130_000), dec!(4_977_970))]
    #[case::paris(3, dec!(0.999), dec!(75.82), dec!(75_740_000), dec!(75_815_810))]
    #[case::half_cent(3, dec!(0.335), dec!(5), dec!(1_670_000), dec!(4_985_070))]
    #[case::quarter_cent(4, dec!(0.4325), dec!(7), dec!(3_020_000), dec!(6_982_658))]
    fn test_build_limit_order_quantizes_immediate_buy_to_cent_budget(
        #[case] tick_decimals: u32,
        #[case] price: Decimal,
        #[case] quantity: Decimal,
        #[case] expected_maker: Decimal,
        #[case] expected_taker: Decimal,
        #[values(PolymarketOrderType::FAK, PolymarketOrderType::FOK)]
        order_type: PolymarketOrderType,
    ) {
        let builder = make_test_builder();

        let order = builder
            .build_limit_order(
                "71321045679252212594626385532706912750332728571942532289631379312455583992563",
                PolymarketOrderSide::Buy,
                price,
                quantity,
                order_type,
                None,
                false,
                tick_decimals,
            )
            .unwrap();

        assert_eq!(order.maker_amount, expected_maker);
        assert_eq!(order.taker_amount, expected_taker);
        assert!(order.maker_amount >= price * order.taker_amount);
        assert!(order.maker_amount < (price + dec!(0.0001)) * order.taker_amount);
        assert!(order.maker_amount <= to_fixed_decimal(quantity * price));
        assert!(order.taker_amount <= to_fixed_decimal(signed_limit_order_quantity(quantity)));
        assert_eq!(
            posted_limit_share_quantity(
                PolymarketOrderSide::Buy,
                price,
                quantity,
                order_type,
                tick_decimals,
            )
            .unwrap(),
            signed_base_quantity(
                order.maker_amount,
                order.taker_amount,
                PolymarketOrderSide::Buy
            ),
        );
    }

    #[rstest]
    fn test_validate_immediate_buy_denies_zero_cent_budget() {
        let order = make_limit_with_quantity(
            OrderSide::Buy,
            Quantity::from("0.01"),
            false,
            false,
            false,
            TimeInForce::Fok,
            Price::from("0.01"),
        );

        let err = PolymarketOrderBuilder::validate_limit_order(&order).unwrap_err();

        assert_eq!(
            err,
            validation_failed(
                "Polymarket FOK BUY maker amount 0.0001 pUSD truncates to zero at 2 decimal places"
            )
        );
    }

    #[rstest]
    #[case::gtc_buy(PolymarketOrderSide::Buy, PolymarketOrderType::GTC, dec!(0.40), dec!(10), 2, dec!(10))]
    #[case::gtc_sell(PolymarketOrderSide::Sell, PolymarketOrderType::GTC, dec!(0.40), dec!(10), 2, dec!(10))]
    #[case::truncated(PolymarketOrderSide::Buy, PolymarketOrderType::GTC, dec!(0.50), dec!(5.009), 2, dec!(5))]
    #[case::immediate_thousandth(
        PolymarketOrderSide::Buy,
        PolymarketOrderType::FAK,
        dec!(0.961),
        dec!(5),
        3,
        dec!(4.99479)
    )]
    #[case::immediate_live(
        PolymarketOrderSide::Buy,
        PolymarketOrderType::FOK,
        dec!(0.227),
        dec!(5),
        3,
        dec!(4.977970)
    )]
    fn test_posted_limit_share_quantity_matches_signed_amounts(
        #[case] side: PolymarketOrderSide,
        #[case] order_type: PolymarketOrderType,
        #[case] price: Decimal,
        #[case] quantity: Decimal,
        #[case] tick_decimals: u32,
        #[case] expected: Decimal,
    ) {
        let shares = posted_limit_share_quantity(side, price, quantity, order_type, tick_decimals)
            .expect("share quantity is representable");

        assert_eq!(shares, expected);
    }

    #[rstest]
    fn test_posted_limit_share_quantity_rejects_zero_immediate_buy_budget() {
        let error = posted_limit_share_quantity(
            PolymarketOrderSide::Buy,
            dec!(0.01),
            dec!(0.01),
            PolymarketOrderType::FAK,
            2,
        )
        .expect_err("cent budget truncates to zero");

        assert_eq!(
            error,
            "Polymarket FAK BUY maker amount 0.0001 pUSD truncates to zero at 2 decimal places"
        );
    }

    #[rstest]
    #[case::gtc_buy(
        PolymarketOrderType::GTC,
        PolymarketOrderSide::Buy,
        dec!(4_805_000),
        dec!(5_000_000),
    )]
    #[case::gtd_buy(
        PolymarketOrderType::GTD,
        PolymarketOrderSide::Buy,
        dec!(4_805_000),
        dec!(5_000_000),
    )]
    #[case::fak_sell(
        PolymarketOrderType::FAK,
        PolymarketOrderSide::Sell,
        dec!(5_000_000),
        dec!(4_805_000),
    )]
    #[case::fok_sell(
        PolymarketOrderType::FOK,
        PolymarketOrderSide::Sell,
        dec!(5_000_000),
        dec!(4_805_000),
    )]
    fn test_build_limit_order_preserves_unaffected_fractional_cent_amounts(
        #[case] order_type: PolymarketOrderType,
        #[case] side: PolymarketOrderSide,
        #[case] expected_maker: Decimal,
        #[case] expected_taker: Decimal,
    ) {
        let builder = make_test_builder();

        let order = builder
            .build_limit_order(
                "71321045679252212594626385532706912750332728571942532289631379312455583992563",
                side,
                dec!(0.961),
                dec!(5),
                order_type,
                None,
                false,
                3,
            )
            .unwrap();

        assert_eq!(order.maker_amount, expected_maker);
        assert_eq!(order.taker_amount, expected_taker);
    }

    #[rstest]
    fn test_validate_limit_order_gtd_with_expire_accepted() {
        // LimitOrder::new enforces GTD + expire_time upstream, so validate_limit_order
        // only needs to accept the valid case and let the lower layer reject mismatched
        // orders. Locking this behavior prevents a future regression where our
        // validator rejects GTD outright (which would break V2 GTD flows, as the V2
        // wire body carries expiration unsigned).
        let order = make_limit(false, false, false, TimeInForce::Gtd);
        assert!(PolymarketOrderBuilder::validate_limit_order(&order).is_ok());
    }

    #[rstest]
    fn test_build_market_buy_order_wire_shape() {
        // Market BUY: `amount` is quote pUSD, so maker_amount = quote spend
        // and taker_amount = computed shares.
        let builder = make_test_builder();
        let order = builder
            .build_market_order(
                "71321045679252212594626385532706912750332728571942532289631379312455583992563",
                PolymarketOrderSide::Buy,
                dec!(0.50),
                dec!(10),
                false,
                2,
            )
            .unwrap();

        assert_eq!(order.expiration, "0");
        assert_eq!(order.builder, POLYMARKET_NAUTILUS_BUILDER_CODE);
        assert_eq!(order.metadata, ZERO_BYTES32);
        assert_eq!(order.side, PolymarketOrderSide::Buy);
        assert!(!order.timestamp.is_empty());
        assert!(!order.signature.expose_secret().is_empty());
        // Wire amounts are micro-pUSD / micro-share mantissas (10^6 scale).
        // Quote-denominated BUY: 10 pUSD spend -> 20 shares at price 0.50.
        assert_eq!(order.maker_amount, dec!(10_000_000));
        assert_eq!(order.taker_amount, dec!(20_000_000));
    }

    #[rstest]
    fn test_build_market_buy_order_rejects_fee_adjusted_amount_below_lot_size() {
        let builder = make_test_builder();
        let adjusted = adjust_market_buy_amount(
            dec!(10),
            dec!(0.009),
            dec!(0.5),
            dec!(0.04),
            dec!(1),
            dec!(0),
        )
        .unwrap();
        assert_eq!(adjusted, dec!(0.008823));

        let err = builder
            .build_market_order(
                "71321045679252212594626385532706912750332728571942532289631379312455583992563",
                PolymarketOrderSide::Buy,
                dec!(0.5),
                adjusted,
                false,
                2,
            )
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Polymarket market BUY amount 0.008823 pUSD truncates to zero at 2 decimal places",
        );
        assert_eq!(builder.last_timestamp_ms.load(Ordering::Relaxed), 0);
    }

    #[rstest]
    #[case::below_next_tick(dec!(700_099), dec!(1_000_000), true)]
    #[case::at_next_tick(dec!(700_100), dec!(1_000_000), false)]
    #[case::above_next_tick(dec!(700_101), dec!(1_000_000), false)]
    #[case::zero_shares(dec!(700_000), dec!(0), false)]
    #[case::zero_budget(dec!(0), dec!(1_000_000), false)]
    fn test_validate_buy_price_rounding(
        #[case] maker: Decimal,
        #[case] taker: Decimal,
        #[case] accepted: bool,
    ) {
        assert_eq!(
            validate_buy_price_rounding(dec!(0.7), maker, taker).is_ok(),
            accepted
        );
    }

    #[rstest]
    #[case::paris(dec!(0.999), dec!(75.74), 3, dec!(75_815_810))]
    #[case::tenth(dec!(0.7), dec!(5), 1, dec!(7_142_000))]
    #[case::cent(dec!(0.07), dec!(1), 2, dec!(14_285_700))]
    #[case::half_cent(dec!(0.335), dec!(1.5), 3, dec!(4_477_610))]
    #[case::quarter_cent(dec!(0.4325), dec!(3), 4, dec!(6_936_416))]
    #[case::ten_thousandth(dec!(0.4275), dec!(100), 4, dec!(233_918_128))]
    fn test_build_market_buy_rounding_preserves_limit_tick(
        #[case] price: Decimal,
        #[case] amount: Decimal,
        #[case] tick_decimals: u32,
        #[case] expected_taker: Decimal,
    ) {
        let order = make_test_builder()
            .build_market_order(
                "1",
                PolymarketOrderSide::Buy,
                price,
                amount,
                false,
                tick_decimals,
            )
            .unwrap();

        assert_eq!(order.maker_amount, to_fixed_decimal(amount));
        assert_eq!(order.taker_amount, expected_taker);
        assert!(order.maker_amount >= price * order.taker_amount);
        assert!(order.maker_amount < (price + dec!(0.0001)) * order.taker_amount);
    }

    #[rstest]
    fn test_build_market_buy_rejects_rounding_across_finer_tick() {
        let builder = make_test_builder();

        let error = builder
            .build_market_order("1", PolymarketOrderSide::Buy, dec!(0.7), dec!(1), false, 1)
            .unwrap_err();

        assert!(error.to_string().contains("can match above limit price"));
        assert_eq!(builder.last_timestamp_ms.load(Ordering::Relaxed), 0);
    }

    #[rstest]
    fn test_build_immediate_buy_rejects_rounding_across_finer_tick(
        #[values(PolymarketOrderType::FAK, PolymarketOrderType::FOK)]
        order_type: PolymarketOrderType,
    ) {
        let builder = make_test_builder();

        // The coarse tick permits three share decimals, but 0.7 can refine to 0.0001,
        // 1 / 1.428 is above 0.7001 even though it is below the cached next tick of 0.8.
        let error = builder
            .build_limit_order(
                "1",
                PolymarketOrderSide::Buy,
                dec!(0.7),
                dec!(1.43),
                order_type,
                None,
                false,
                1,
            )
            .unwrap_err();

        assert!(error.to_string().contains("can match above limit price"));
        assert!(
            posted_limit_share_quantity(
                PolymarketOrderSide::Buy,
                dec!(0.7),
                dec!(1.43),
                order_type,
                1,
            )
            .is_err()
        );
        assert_eq!(builder.last_timestamp_ms.load(Ordering::Relaxed), 0);
    }

    #[rstest]
    fn test_build_market_sell_order_wire_shape() {
        // Market SELL: `amount` is shares, so maker_amount = shares
        // and taker_amount = computed pUSD proceeds.
        let builder = make_test_builder();
        let order = builder
            .build_market_order(
                "71321045679252212594626385532706912750332728571942532289631379312455583992563",
                PolymarketOrderSide::Sell,
                dec!(0.50),
                dec!(20),
                false,
                2,
            )
            .unwrap();

        assert_eq!(order.expiration, "0");
        assert_eq!(order.side, PolymarketOrderSide::Sell);
        assert_eq!(order.maker_amount, dec!(20_000_000));
        assert_eq!(order.taker_amount, dec!(10_000_000));
        assert!(!order.signature.expose_secret().is_empty());
    }

    #[rstest]
    fn test_generate_salt_uniqueness() {
        let s1 = generate_salt();
        let s2 = generate_salt();
        assert_ne!(s1, s2);
    }

    #[rstest]
    fn test_generate_salt_within_53_bits() {
        for _ in 0..100 {
            let s = generate_salt();
            assert!(s < (1_u64 << 53));
        }
    }

    // Limit order amount tests
    // qty truncated to LOT_SIZE_SCALE=2 first, then computed side truncated to precision
    #[rstest]
    #[case(dec!(0.50), dec!(100), PolymarketOrderSide::Buy, 2, dec!(50_000_000), dec!(100_000_000))]
    #[case(dec!(0.50), dec!(100), PolymarketOrderSide::Sell, 2, dec!(100_000_000), dec!(50_000_000))]
    #[case(dec!(0.75), dec!(200), PolymarketOrderSide::Buy, 2, dec!(150_000_000), dec!(200_000_000))]
    // qty=23.456 → trunc(2)=23.45, maker=(23.45*0.567).trunc(5)=13.29615→13_296_150
    #[case(dec!(0.567), dec!(23.456), PolymarketOrderSide::Buy, 3, dec!(13_296_150), dec!(23_450_000))]
    #[case(dec!(0.55), dec!(10), PolymarketOrderSide::Buy, 1, dec!(5_500_000), dec!(10_000_000))]
    fn test_compute_maker_taker_amounts(
        #[case] price: Decimal,
        #[case] quantity: Decimal,
        #[case] side: PolymarketOrderSide,
        #[case] tick_decimals: u32,
        #[case] expected_maker: Decimal,
        #[case] expected_taker: Decimal,
    ) {
        let (maker, taker) = compute_maker_taker_amounts(price, quantity, side, tick_decimals);
        assert_eq!(maker, expected_maker);
        assert_eq!(taker, expected_taker);
    }

    // SDK parity vectors lifted from `polymarket-rs-clob-client-v2`'s
    // `tests/order.rs::lifecycle::limit::{buy,sell}::should_succeed_*`. They
    // pin (price, size, tick_size) to specific signed maker/taker amounts;
    // any drift in our truncation or scale logic is caught against the
    // reference SDK directly. Covers all four documented tick sizes on both
    // sides plus a handful of decimal-accuracy edge cases.
    #[rstest]
    // tick=0.1 (decimals=1)
    #[case::buy_tick_tenth(
        dec!(0.5), dec!(21.04), PolymarketOrderSide::Buy, 1,
        dec!(10_520_000), dec!(21_040_000),
    )]
    #[case::sell_tick_tenth(
        dec!(0.5), dec!(21.04), PolymarketOrderSide::Sell, 1,
        dec!(21_040_000), dec!(10_520_000),
    )]
    // tick=0.01 (decimals=2)
    #[case::buy_tick_hundredth(
        dec!(0.56), dec!(21.04), PolymarketOrderSide::Buy, 2,
        dec!(11_782_400), dec!(21_040_000),
    )]
    #[case::sell_tick_hundredth(
        dec!(0.56), dec!(21.04), PolymarketOrderSide::Sell, 2,
        dec!(21_040_000), dec!(11_782_400),
    )]
    #[case::buy_decimal_accuracy_24(
        dec!(0.24), dec!(15), PolymarketOrderSide::Buy, 2,
        dec!(3_600_000), dec!(15_000_000),
    )]
    #[case::buy_decimal_accuracy_82(
        dec!(0.82), dec!(101), PolymarketOrderSide::Buy, 2,
        dec!(82_820_000), dec!(101_000_000),
    )]
    #[case::buy_decimal_accuracy_18233(
        dec!(0.58), dec!(18233.33), PolymarketOrderSide::Buy, 2,
        dec!(10_575_331_400), dec!(18_233_330_000),
    )]
    // tick=0.001 (decimals=3)
    #[case::buy_tick_thousandth(
        dec!(0.056), dec!(21.04), PolymarketOrderSide::Buy, 3,
        dec!(1_178_240), dec!(21_040_000),
    )]
    #[case::sell_tick_thousandth(
        dec!(0.056), dec!(21.04), PolymarketOrderSide::Sell, 3,
        dec!(21_040_000), dec!(1_178_240),
    )]
    // tick=0.0001 (decimals=4)
    #[case::buy_tick_ten_thousandth(
        dec!(0.0056), dec!(21.04), PolymarketOrderSide::Buy, 4,
        dec!(117_824), dec!(21_040_000),
    )]
    #[case::sell_tick_ten_thousandth(
        dec!(0.0056), dec!(21.04), PolymarketOrderSide::Sell, 4,
        dec!(21_040_000), dec!(117_824),
    )]
    fn test_compute_maker_taker_amounts_sdk_parity(
        #[case] price: Decimal,
        #[case] quantity: Decimal,
        #[case] side: PolymarketOrderSide,
        #[case] tick_decimals: u32,
        #[case] expected_maker: Decimal,
        #[case] expected_taker: Decimal,
    ) {
        let (maker, taker) = compute_maker_taker_amounts(price, quantity, side, tick_decimals);
        assert_eq!(maker, expected_maker);
        assert_eq!(taker, expected_taker);
    }

    // Market order amount tests
    // amount truncated to LOT_SIZE_SCALE=2 first, then computed side truncated to precision
    #[rstest]
    #[case(dec!(0.50), dec!(50), PolymarketOrderSide::Buy, 2, dec!(50_000_000), dec!(100_000_000))]
    #[case(dec!(0.50), dec!(100), PolymarketOrderSide::Sell, 2, dec!(100_000_000), dec!(50_000_000))]
    #[case(dec!(0.75), dec!(150), PolymarketOrderSide::Buy, 2, dec!(150_000_000), dec!(200_000_000))]
    #[case(dec!(0.96), dec!(5.208), PolymarketOrderSide::Sell, 2, dec!(5_200_000), dec!(4_992_000))]
    // amt=23.696681 → trunc(2)=23.69, taker=(23.69*0.211).trunc(5)=4.99859→4_998_590
    #[case(dec!(0.211), dec!(23.696681), PolymarketOrderSide::Sell, 3, dec!(23_690_000), dec!(4_998_590))]
    // Captured 5 pUSD BUY at 0.66 signs 7.5757 shares; the venue filled 7.575758
    #[case(dec!(0.66), dec!(5), PolymarketOrderSide::Buy, 2, dec!(5_000_000), dec!(7_575_700))]
    fn test_compute_market_maker_taker_amounts(
        #[case] price: Decimal,
        #[case] amount: Decimal,
        #[case] side: PolymarketOrderSide,
        #[case] tick_decimals: u32,
        #[case] expected_maker: Decimal,
        #[case] expected_taker: Decimal,
    ) {
        let (maker, taker) = compute_market_maker_taker_amounts(price, amount, side, tick_decimals);
        assert_eq!(maker, expected_maker);
        assert_eq!(taker, expected_taker);
    }

    #[rstest]
    fn test_compute_maker_taker_qty_truncated_to_lot_size() {
        // qty=23.456 → trunc(2)=23.45, tick_decimals=3 → precision=5
        // BUY: maker=(23.45*0.567).trunc(5)=13.29615→13_296_150, taker=23.45→23_450_000
        let (maker, taker) =
            compute_maker_taker_amounts(dec!(0.567), dec!(23.456), PolymarketOrderSide::Buy, 3);
        assert_eq!(maker, dec!(13_296_150));
        assert_eq!(taker, dec!(23_450_000));
    }

    #[rstest]
    fn test_compute_maker_taker_zero_amounts() {
        let (maker, taker) =
            compute_maker_taker_amounts(dec!(0.50), dec!(0), PolymarketOrderSide::Buy, 2);
        assert_eq!(maker, dec!(0));
        assert_eq!(taker, dec!(0));
    }

    #[rstest]
    fn test_compute_maker_taker_tick_decimals_1() {
        let (maker, taker) =
            compute_maker_taker_amounts(dec!(0.3), dec!(50), PolymarketOrderSide::Buy, 1);
        assert_eq!(maker, dec!(15_000_000));
        assert_eq!(taker, dec!(50_000_000));
    }

    #[rstest]
    fn test_compute_maker_taker_tick_decimals_3_sell() {
        // qty=15.123 → trunc(2)=15.12
        // SELL: maker=15.12→15_120_000, taker=(15.12*0.789).trunc(5)=11.92968→11_929_680
        let (maker, taker) =
            compute_maker_taker_amounts(dec!(0.789), dec!(15.123), PolymarketOrderSide::Sell, 3);
        assert_eq!(maker, dec!(15_120_000));
        assert_eq!(taker, dec!(11_929_680));
    }

    #[rstest]
    fn test_compute_market_maker_taker_zero_amount() {
        let (maker, taker) =
            compute_market_maker_taker_amounts(dec!(0.50), dec!(0), PolymarketOrderSide::Buy, 2);
        assert_eq!(maker, dec!(0));
        assert_eq!(taker, dec!(0));
    }

    #[rstest]
    fn test_compute_market_sell_position_close() {
        // Reproduces the live bug: position=23.696681 shares, price=0.211, tick_decimals=3
        // Without truncation: maker=23_696_681 (6 decimals) → rejected by CLOB
        // With truncation: amt=23.69 → maker=23_690_000 (2 decimals) → accepted
        let (maker, taker) = compute_market_maker_taker_amounts(
            dec!(0.211),
            dec!(23.696681),
            PolymarketOrderSide::Sell,
            3,
        );
        assert_eq!(maker, dec!(23_690_000));
        // 23.69 * 0.211 = 4.99859, trunc(5) = 4.99859
        assert_eq!(taker, dec!(4_998_590));
        // Verify maker has max 2 decimal precision: 23_690_000 / 1_000_000 = 23.69
        assert_eq!(maker % dec!(10_000), dec!(0));
        // Verify taker has max 5 decimal precision: 4_998_590 / 1_000_000 = 4.99859
        assert_eq!(taker % dec!(10), dec!(0));
    }

    #[rstest]
    fn test_to_fixed_decimal_basic() {
        assert_eq!(to_fixed_decimal(dec!(13.29955)), dec!(13_299_550));
        assert_eq!(to_fixed_decimal(dec!(100)), dec!(100_000_000));
        assert_eq!(to_fixed_decimal(dec!(0)), dec!(0));
    }
}
