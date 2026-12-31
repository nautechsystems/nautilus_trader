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

//! Conversion functions that translate AX API schemas into Nautilus types.

use std::io::{Cursor, Write};

use anyhow::Context;
use nautilus_core::nanos::UnixNanos;
pub use nautilus_core::serialization::{
    deserialize_decimal_from_str, deserialize_decimal_or_zero, deserialize_optional_decimal,
    deserialize_optional_decimal_from_str, deserialize_optional_decimal_or_zero,
    deserialize_optional_decimal_str, parse_decimal, parse_optional_decimal,
    serialize_decimal_as_str, serialize_optional_decimal_as_str,
};
use nautilus_model::{
    data::BarSpecification,
    enums::AggressorSide,
    identifiers::{ClientOrderId, TradeId},
    types::{Price, Quantity, fixed::FIXED_PRECISION, quantity::QuantityRaw},
};

use super::enums::AxCandleWidth;

const NANOSECONDS_IN_SECOND: u64 = 1_000_000_000;

/// Converts an AX epoch-seconds timestamp to [`UnixNanos`].
///
/// # Errors
///
/// Returns an error if `seconds` is negative (malformed data from AX).
pub fn ax_timestamp_s_to_unix_nanos(seconds: i64) -> anyhow::Result<UnixNanos> {
    anyhow::ensure!(
        seconds >= 0,
        "AX timestamp must be non-negative, was {seconds}"
    );
    (seconds as u64)
        .checked_mul(NANOSECONDS_IN_SECOND)
        .map(UnixNanos::from)
        .with_context(|| format!("AX timestamp out of range, was {seconds}"))
}

/// Converts AX `ts` (seconds) + `tn` (nanoseconds) fields to [`UnixNanos`].
///
/// # Errors
///
/// Returns an error if `seconds` is negative (malformed data from AX).
pub fn ax_timestamp_stn_to_unix_nanos(seconds: i64, nanos: i64) -> anyhow::Result<UnixNanos> {
    anyhow::ensure!(
        seconds >= 0,
        "AX timestamp must be non-negative, was {seconds}"
    );
    let nanos_part = nanos.max(0) as u64;
    (seconds as u64)
        .checked_mul(NANOSECONDS_IN_SECOND)
        .and_then(|ts| ts.checked_add(nanos_part))
        .map(UnixNanos::from)
        .with_context(|| format!("AX timestamp out of range, was {seconds}"))
}

/// Converts an AX nanosecond timestamp to [`UnixNanos`].
///
/// # Errors
///
/// Returns an error if `nanos` is negative (malformed data from AX).
pub fn ax_timestamp_ns_to_unix_nanos(nanos: i64) -> anyhow::Result<UnixNanos> {
    anyhow::ensure!(
        nanos >= 0,
        "AX timestamp_ns must be non-negative, was {nanos}"
    );
    Ok(UnixNanos::from(nanos as u64))
}

/// Domain separator for the market-data trade identity digest.
///
/// Changing this invalidates every AX `TradeId` already published or persisted, so bump the
/// version suffix only as a deliberate decision.
const TRADE_ID_DOMAIN: &[u8] = b"nautilus-architect-ax/trade-id/v1";

/// Creates a [`TradeId`] for an AX market-data trade.
///
/// AX publishes no trade identifier for market data: `GET /trades` and the market-data WebSocket
/// both carry only `ts`, `tn`, `s`, `p`, `q`, and `d`, and `tn` is the nanosecond component of the
/// timestamp rather than a sequence number. The composed timestamp alone is not unique either,
/// because one aggressor sweeping several levels reports multiple prints at an identical `ts` and
/// `tn`. Across 100 sandbox trades on 2026-07-25, `GBPUSD-PERP` yielded only 64 distinct
/// timestamps.
///
/// The identity is therefore the composed timestamp plus a digest over the price, quantity, and
/// aggressor side, which separated 99 of those 100 prints. Two prints identical in all five
/// fields remain indistinguishable; nothing the venue publishes separates them. A sandbox run on
/// 2026-07-25 observed exactly that, two `JPYUSD-PERP` prints agreeing on timestamp, price,
/// quantity, and side, so the residual is real rather than theoretical at roughly 1 to 4 percent
/// of prints.
///
/// That residual is accepted because a duplicate here cannot reach an execution. Live fills carry
/// the venue's own identifiers, `fill.trade_id` on REST and `execution.tid` on the orders
/// WebSocket, and the backtest matching engine mints its own trade IDs with a per-timestamp
/// counter. This function is called only from the two market-data `parse_trade_tick` functions, so
/// a duplicate is a market-data fidelity limit and never an execution or position-accounting risk.
/// Only a consumer that itself deduplicates on [`TradeId`] is affected; nothing in the Nautilus
/// data path compares them.
///
/// Both transports must call this so the same trade fetched historically and received live gets
/// one identity. The digest covers the parsed [`Price`] and [`Quantity`] rather than the wire
/// text, because AX sends the same price as `"1.339700000000"` over REST and in a shorter form
/// over the WebSocket.
///
/// Both REST and WebSocket trade models require the aggressor side, preserving identity across
/// transports for the same print.
///
/// The decimal timestamp and 16-digit hexadecimal digest are separated by a hyphen. A timestamp
/// beyond 19 digits exceeds [`TradeId`]'s 36-character maximum and returns an error rather than
/// silently truncating.
///
/// # Errors
///
/// Returns an error if the composed identity is not a valid [`TradeId`].
pub fn create_architect_trade_id(
    ts_event: UnixNanos,
    price: Price,
    quantity: Quantity,
    aggressor_side: AggressorSide,
) -> anyhow::Result<TradeId> {
    const FAILED: &str = "Failed to create TradeId";

    // Normalized decimals, not raw fixed-point, so the identity survives a precision change
    let price = price.as_decimal().normalize();
    let quantity = quantity.as_decimal().normalize();

    let side = match aggressor_side {
        AggressorSide::NoAggressor => b'N',
        AggressorSide::Buy => b'B',
        AggressorSide::Sell => b'S',
    };

    // One-shot hashing avoids streaming setup for this fixed-size trade identity
    let mut input = [0_u8; TRADE_ID_DOMAIN.len() + 8 + 16 + 4 + 16 + 4 + 1];
    let mut offset = 0;
    for part in [
        TRADE_ID_DOMAIN,
        &ts_event.as_u64().to_be_bytes(),
        &price.mantissa().to_be_bytes(),
        &price.scale().to_be_bytes(),
        &quantity.mantissa().to_be_bytes(),
        &quantity.scale().to_be_bytes(),
        &[side],
    ] {
        let end = offset + part.len();
        input[offset..end].copy_from_slice(part);
        offset = end;
    }

    let suffix = blake3_prefix(&input);

    // Hold even a 20-digit timestamp so TradeId still rejects IDs beyond its capacity
    let mut buffer = [0_u8; 37];
    let mut cursor = Cursor::new(buffer.as_mut_slice());
    write!(cursor, "{}-{suffix:016x}", ts_event.as_u64()).context(FAILED)?;
    let len = cursor.position() as usize;

    TradeId::from_bytes(&buffer[..len]).context(FAILED)
}

/// Maps a Nautilus [`BarSpecification`] to an [`AxCandleWidth`].
///
/// # Errors
///
/// Returns an error if the bar specification is not supported by Ax.
pub fn map_bar_spec_to_candle_width(spec: &BarSpecification) -> anyhow::Result<AxCandleWidth> {
    AxCandleWidth::try_from(spec)
}

/// Converts a [`Quantity`] to an i64 contract count for AX orders.
///
/// AX uses integer contracts only. Uses integer arithmetic to avoid
/// floating-point precision issues.
///
/// # Errors
///
/// Returns an error if:
/// - The quantity represents a fractional number of contracts.
/// - The quantity is zero.
pub fn quantity_to_contracts(quantity: Quantity) -> anyhow::Result<u64> {
    let raw = quantity.raw();
    let scale = 10_u64.pow(FIXED_PRECISION as u32) as QuantityRaw;

    // AX requires whole contract quantities
    if !raw.is_multiple_of(scale) {
        anyhow::bail!(
            "AX requires whole contract quantities, was {}",
            quantity.as_f64()
        );
    }

    // QuantityRaw is u128 under the `high-precision` feature and u64 otherwise,
    // so the narrowing cast is conditional on the active feature set.
    #[allow(clippy::unnecessary_cast)]
    let contracts = (raw / scale) as u64;
    if contracts == 0 {
        anyhow::bail!("Order quantity must be at least 1 contract");
    }
    Ok(contracts)
}

/// Converts a [`ClientOrderId`] to a deterministic AX `cid` in the non-negative `int64` range.
///
/// Inbound WebSocket `cid` values remain `u64` because venue messages can exceed `int64`.
#[must_use]
pub fn client_order_id_to_cid(client_order_id: &ClientOrderId) -> u64 {
    blake3_prefix(client_order_id.as_str().as_bytes()) & i64::MAX as u64
}

fn blake3_prefix(input: &[u8]) -> u64 {
    let hash = blake3::hash(input);
    let mut digest = [0_u8; 8];
    digest.copy_from_slice(&hash.as_bytes()[..8]);
    u64::from_be_bytes(digest)
}

/// Creates a [`ClientOrderId`] from a cid value.
///
/// Used when we receive an order with a cid but cannot resolve it to the
/// original `ClientOrderId` (e.g., after restart when in-memory mapping is lost).
#[must_use]
pub fn cid_to_client_order_id(cid: u64) -> ClientOrderId {
    ClientOrderId::new(format!("CID-{cid}"))
}

#[cfg(test)]
mod tests {
    use nautilus_model::{
        enums::{BarAggregation, PriceType},
        identifiers::ClientOrderId,
        types::Quantity,
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    use super::*;

    /// The composed timestamp of the captured `EURUSD-PERP` trade shared by the REST and
    /// WebSocket fixtures.
    const CAPTURED_TS_EVENT: u64 = 1_766_193_240_334_589_144;

    fn captured_trade_id() -> TradeId {
        create_architect_trade_id(
            UnixNanos::from(CAPTURED_TS_EVENT),
            Price::from_decimal_dp(dec!(1.1719), 4).unwrap(),
            Quantity::from_decimal_dp(dec!(400), 0).unwrap(),
            AggressorSide::Buy,
        )
        .unwrap()
    }

    #[rstest]
    fn test_create_architect_trade_id_format() {
        let trade_id = captured_trade_id().to_string();

        let (timestamp, digest) = trade_id.split_once('-').unwrap();

        assert_eq!(trade_id.len(), 36);
        assert_eq!(timestamp, CAPTURED_TS_EVENT.to_string());
        assert_eq!(digest.len(), 16);
        assert!(digest.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[rstest]
    #[case(0, AggressorSide::Buy, "0-d66565de305e3202")]
    #[case(9, AggressorSide::Buy, "9-234d0e8a3df3ae3a")]
    #[case(10, AggressorSide::Buy, "10-530bf8286ba92b03")]
    #[case(11, AggressorSide::Buy, "11-011253287c67070e")]
    #[case(
        CAPTURED_TS_EVENT,
        AggressorSide::Buy,
        "1766193240334589144-38b4fe5a94a253d0"
    )]
    #[case(
        CAPTURED_TS_EVENT,
        AggressorSide::Sell,
        "1766193240334589144-5e683093e85c0d45"
    )]
    #[case(
        CAPTURED_TS_EVENT,
        AggressorSide::NoAggressor,
        "1766193240334589144-925e31984d86a444"
    )]
    #[case(
        9_999_999_999_999_999_999,
        AggressorSide::Buy,
        "9999999999999999999-9b3cb6ef2c9195a6"
    )]
    fn test_create_architect_trade_id_preserves_bytes(
        #[case] timestamp: u64,
        #[case] aggressor_side: AggressorSide,
        #[case] expected: &str,
    ) {
        let trade_id = create_architect_trade_id(
            UnixNanos::from(timestamp),
            Price::from_decimal_dp(dec!(1.1719), 4).unwrap(),
            Quantity::from_decimal_dp(dec!(400), 0).unwrap(),
            aggressor_side,
        )
        .unwrap();

        assert_eq!(trade_id.as_str(), expected);
    }

    #[rstest]
    fn test_create_architect_trade_id_is_deterministic() {
        assert_eq!(captured_trade_id(), captured_trade_id());
    }

    #[rstest]
    fn test_create_architect_trade_id_ignores_trailing_wire_zeros() {
        // AX sends this price as "1.1719" on the WebSocket and "1.171900000000" on REST
        let padded = create_architect_trade_id(
            UnixNanos::from(CAPTURED_TS_EVENT),
            Price::from_decimal_dp(dec!(1.17190000), 4).unwrap(),
            Quantity::from_decimal_dp(dec!(400.00), 0).unwrap(),
            AggressorSide::Buy,
        )
        .unwrap();

        assert_eq!(padded, captured_trade_id());
    }

    #[rstest]
    fn test_create_architect_trade_id_ignores_instrument_precision() {
        // A venue tick size change between a historical request and the live stream must not
        // split one trade into two identities.
        let wider = create_architect_trade_id(
            UnixNanos::from(CAPTURED_TS_EVENT),
            Price::from_decimal_dp(dec!(1.1719), 6).unwrap(),
            Quantity::from_decimal_dp(dec!(400), 2).unwrap(),
            AggressorSide::Buy,
        )
        .unwrap();

        assert_eq!(wider, captured_trade_id());
    }

    #[rstest]
    #[case(dec!(1.1720), dec!(400), AggressorSide::Buy)]
    #[case(dec!(1.1719), dec!(100), AggressorSide::Buy)]
    #[case(dec!(1.1719), dec!(400), AggressorSide::Sell)]
    #[case(dec!(1.1719), dec!(400), AggressorSide::NoAggressor)]
    fn test_create_architect_trade_id_separates_prints_within_one_timestamp(
        #[case] price: Decimal,
        #[case] quantity: Decimal,
        #[case] aggressor_side: AggressorSide,
    ) {
        let other = create_architect_trade_id(
            UnixNanos::from(CAPTURED_TS_EVENT),
            Price::from_decimal_dp(price, 4).unwrap(),
            Quantity::from_decimal_dp(quantity, 0).unwrap(),
            aggressor_side,
        )
        .unwrap();

        assert_ne!(other, captured_trade_id());
    }

    #[rstest]
    #[case(10_000_000_000_000_000_000)]
    #[case(u64::MAX)]
    fn test_create_architect_trade_id_rejects_timestamp_beyond_capacity(#[case] timestamp: u64) {
        // Twenty-digit timestamps exceed the 36-character format
        let error = create_architect_trade_id(
            UnixNanos::from(timestamp),
            Price::from_decimal_dp(dec!(1.1719), 4).unwrap(),
            Quantity::from_decimal_dp(dec!(400), 0).unwrap(),
            AggressorSide::Buy,
        )
        .unwrap_err();

        assert_eq!(error.to_string(), "Failed to create TradeId");
    }

    #[rstest]
    fn test_client_order_id_to_cid_stable_wire_value() {
        let client_order_id = ClientOrderId::new("O-20240101-000001");

        assert_eq!(
            client_order_id_to_cid(&client_order_id),
            8_319_973_616_005_520_571
        );
    }

    #[rstest]
    fn test_client_order_id_to_cid_different_ids() {
        let coid1 = ClientOrderId::new("O-20240101-000001");
        let coid2 = ClientOrderId::new("O-20240101-000002");

        let cid1 = client_order_id_to_cid(&coid1);
        let cid2 = client_order_id_to_cid(&coid2);

        assert_ne!(cid1, cid2);
    }

    #[rstest]
    fn test_client_order_id_to_cid_fits_signed_64_bit_range() {
        let coid = ClientOrderId::new("O-20260720-055815-001-001-1");

        let cid = client_order_id_to_cid(&coid);

        assert!(i64::try_from(cid).is_ok());
    }

    #[rstest]
    #[case("O-1")]
    #[case("O-SHORT")]
    #[case("O-20240101-000001")]
    #[case("Order-with-dashes-and-digits-12345")]
    #[case("SINGLE")]
    #[case("a")]
    #[case("X")]
    #[case("LONG-ABCDEFGHIJKLMNOPQRSTUVWXYZ-0123456789")]
    fn test_client_order_id_to_cid_stable_across_varied_inputs(#[case] value: &str) {
        // The hash must be deterministic for any valid ClientOrderId, and the
        // recovered ClientOrderId via cid_to_client_order_id must match the
        // "CID-{cid}" format so reconciliation can resolve lost mappings.
        let coid = ClientOrderId::new(value);
        let cid_a = client_order_id_to_cid(&coid);
        let cid_b = client_order_id_to_cid(&coid);
        assert_eq!(cid_a, cid_b, "hash must be deterministic");

        let recovered = cid_to_client_order_id(cid_a);
        assert!(
            recovered.inner().starts_with("CID-"),
            "recovered id should have CID prefix: {recovered}",
        );
        assert!(
            !recovered.inner().is_empty(),
            "recovered id should not be empty",
        );
    }

    #[rstest]
    fn test_client_order_id_to_cid_collision_resistance_small_corpus() {
        // Collision-free over a handful of distinct client order IDs.
        let values = [
            "O-1",
            "O-2",
            "O-10",
            "O-11",
            "O-20240101-000001",
            "O-20240101-000002",
            "strategy-a/1",
            "strategy-a/2",
            "strategy-b/1",
        ];

        let mut seen = std::collections::HashSet::new();
        for v in values {
            let coid = ClientOrderId::new(v);
            let cid = client_order_id_to_cid(&coid);
            assert!(seen.insert(cid), "cid collision for {v}");
        }
    }

    #[rstest]
    fn test_quantity_to_contracts_valid_precision_zero() {
        let qty = Quantity::new(10.0, 0);
        let result = quantity_to_contracts(qty);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 10);
    }

    #[rstest]
    fn test_quantity_to_contracts_valid_with_precision() {
        // Whole number with non-zero precision should work
        let qty = Quantity::new(10.0, 2);
        let result = quantity_to_contracts(qty);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 10);
    }

    #[rstest]
    fn test_quantity_to_contracts_fractional_rejects() {
        let qty = Quantity::new(10.5, 1);
        let result = quantity_to_contracts(qty);
        assert!(result.is_err());
    }

    #[rstest]
    fn test_quantity_to_contracts_zero_rejects() {
        let qty = Quantity::new(0.0, 0);
        let result = quantity_to_contracts(qty);
        assert!(result.is_err());
    }

    #[rstest]
    fn test_map_bar_spec_1_second() {
        let spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
        let result = map_bar_spec_to_candle_width(&spec);
        assert!(result.is_ok());
        assert!(matches!(result.unwrap(), AxCandleWidth::Seconds1));
    }

    #[rstest]
    fn test_map_bar_spec_5_second() {
        let spec = BarSpecification::new(5, BarAggregation::Second, PriceType::Last);
        let result = map_bar_spec_to_candle_width(&spec);
        assert!(result.is_ok());
        assert!(matches!(result.unwrap(), AxCandleWidth::Seconds5));
    }

    #[rstest]
    fn test_map_bar_spec_1_minute() {
        let spec = BarSpecification::new(1, BarAggregation::Minute, PriceType::Last);
        let result = map_bar_spec_to_candle_width(&spec);
        assert!(result.is_ok());
        assert!(matches!(result.unwrap(), AxCandleWidth::Minutes1));
    }

    #[rstest]
    #[case(PriceType::Mark)]
    #[case(PriceType::Index)]
    fn test_map_bar_spec_rejects_reference_candles(#[case] price_type: PriceType) {
        let spec = BarSpecification::new(1, BarAggregation::Minute, price_type);
        let error = map_bar_spec_to_candle_width(&spec).unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("AX candles do not support {price_type} bars")
        );
    }

    #[rstest]
    fn test_map_bar_spec_5_minute() {
        let spec = BarSpecification::new(5, BarAggregation::Minute, PriceType::Last);
        let result = map_bar_spec_to_candle_width(&spec);
        assert!(result.is_ok());
        assert!(matches!(result.unwrap(), AxCandleWidth::Minutes5));
    }

    #[rstest]
    fn test_map_bar_spec_15_minute() {
        let spec = BarSpecification::new(15, BarAggregation::Minute, PriceType::Last);
        let result = map_bar_spec_to_candle_width(&spec);
        assert!(result.is_ok());
        assert!(matches!(result.unwrap(), AxCandleWidth::Minutes15));
    }

    #[rstest]
    fn test_map_bar_spec_1_hour() {
        let spec = BarSpecification::new(1, BarAggregation::Hour, PriceType::Last);
        let result = map_bar_spec_to_candle_width(&spec);
        assert!(result.is_ok());
        assert!(matches!(result.unwrap(), AxCandleWidth::Hours1));
    }

    #[rstest]
    fn test_map_bar_spec_1_day() {
        let spec = BarSpecification::new(1, BarAggregation::Day, PriceType::Last);
        let result = map_bar_spec_to_candle_width(&spec);
        assert!(result.is_ok());
        assert!(matches!(result.unwrap(), AxCandleWidth::Days1));
    }

    #[rstest]
    fn test_map_bar_spec_unsupported_step() {
        let spec = BarSpecification::new(3, BarAggregation::Minute, PriceType::Last);
        let result = map_bar_spec_to_candle_width(&spec);
        assert!(result.is_err());
    }

    #[rstest]
    fn test_map_bar_spec_unsupported_aggregation() {
        let spec = BarSpecification::new(1, BarAggregation::Tick, PriceType::Last);
        let result = map_bar_spec_to_candle_width(&spec);
        assert!(result.is_err());
    }

    #[rstest]
    fn test_ax_timestamp_s_to_unix_nanos_valid() {
        let result = ax_timestamp_s_to_unix_nanos(1_000).unwrap();
        assert_eq!(result, UnixNanos::from(1_000_000_000_000_u64));
    }

    #[rstest]
    fn test_ax_timestamp_s_to_unix_nanos_zero() {
        let result = ax_timestamp_s_to_unix_nanos(0).unwrap();
        assert_eq!(result, UnixNanos::from(0_u64));
    }

    #[rstest]
    fn test_ax_timestamp_s_to_unix_nanos_negative_errors() {
        assert!(ax_timestamp_s_to_unix_nanos(-1).is_err());
    }

    #[rstest]
    fn test_ax_timestamp_ns_to_unix_nanos_valid() {
        let result = ax_timestamp_ns_to_unix_nanos(1_000_000_000).unwrap();
        assert_eq!(result, UnixNanos::from(1_000_000_000_u64));
    }

    #[rstest]
    fn test_ax_timestamp_ns_to_unix_nanos_negative_errors() {
        assert!(ax_timestamp_ns_to_unix_nanos(-1).is_err());
    }

    #[rstest]
    fn test_ax_timestamp_stn_to_unix_nanos_combines_seconds_and_nanos() {
        let result = ax_timestamp_stn_to_unix_nanos(1_000, 500).unwrap();
        assert_eq!(result, UnixNanos::from(1_000_000_000_500_u64));
    }

    #[rstest]
    fn test_ax_timestamp_stn_to_unix_nanos_zero_nanos() {
        let result = ax_timestamp_stn_to_unix_nanos(1_000, 0).unwrap();
        assert_eq!(result, UnixNanos::from(1_000_000_000_000_u64));
    }

    #[rstest]
    fn test_ax_timestamp_stn_to_unix_nanos_negative_seconds_errors() {
        assert!(ax_timestamp_stn_to_unix_nanos(-1, 0).is_err());
    }

    #[rstest]
    fn test_ax_timestamp_stn_to_unix_nanos_negative_nanos_clamps_to_zero() {
        let result = ax_timestamp_stn_to_unix_nanos(1_000, -1).unwrap();
        assert_eq!(result, UnixNanos::from(1_000_000_000_000_u64));
    }
}
