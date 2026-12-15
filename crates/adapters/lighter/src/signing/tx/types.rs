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

//! Strongly typed Lighter L2 transaction payloads.
//!
//! Each tx-info struct carries the fields the venue's sequencer reduces into
//! the signed message. The trait [`LighterTx`] expresses the two pieces of
//! per-tx-type information the encoder needs: the discriminant (`tx_type`)
//! and the body element sequence used as the Poseidon2 preimage.
//!
//! Field order in [`LighterTx::push_body_elements`] is locked: it matches
//! the `Hash(lighterChainId)` method on each `txtypes.L2*TxInfo` Go struct.
//! Any reordering breaks the byte-equality property the Layer 2 oracle
//! vectors enforce.

use crate::{
    common::enums::{
        LighterCancelAllTimeInForce, LighterGroupingType, LighterSelfTradeBehaviorMode,
        LighterSelfTradeEqualityMode, LighterTxType,
    },
    signing::{
        field::Fp,
        hash::{HASH_OUT, hash_no_pad, hash_two_to_one},
    },
};

/// Number of attribute slots reserved per L2 transaction.
///
/// Mirrors the upstream `NbAttributesPerTx` constant; the attribute hash is
/// padded out to this width so its preimage shape is the same regardless of
/// how many attributes are populated.
pub(super) const NB_ATTRIBUTES_PER_TX: usize = 4;

const ATTR_TYPE_INTEGRATOR_ACCOUNT_INDEX: u8 = 1;
const ATTR_TYPE_INTEGRATOR_TAKER_FEE: u8 = 2;
const ATTR_TYPE_INTEGRATOR_MAKER_FEE: u8 = 3;
const ATTR_TYPE_SKIP_NONCE: u8 = 4;
const ATTR_TYPE_CANCEL_ALL_MARKET_INDEX: u8 = 5;
const ATTR_TYPE_SELF_TRADE_BEHAVIOR_MODE: u8 = 6;
const ATTR_TYPE_SELF_TRADE_EQUALITY_MODE: u8 = 7;
const ATTR_TYPE_ORDER_VERSION: u8 = 8;
const NIL_MARKET_INDEX: i64 = 255;

pub(crate) const MAX_INTEGRATOR_ACCOUNT_INDEX: u64 = (1 << 48) - 2;
pub(crate) const MAX_INTEGRATOR_FEE: u32 = 1_000_000;
pub(crate) const MAX_ORDER_VERSION: u64 = (1 << 48) - 1;

/// Per-transaction L2 attributes.
///
/// Default-valued attributes do not contribute to the signed hash. Explicit
/// self-trade defaults are still emitted in JSON and count toward the four-attribute limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct L2TxAttributes {
    /// Integrator account index.
    pub integrator_account_index: u64,
    /// Integrator taker fee in fee-tick units.
    pub integrator_taker_fee: u32,
    /// Integrator maker fee in fee-tick units.
    pub integrator_maker_fee: u32,
    /// `1` to instruct the sequencer to skip nonce bookkeeping for this tx.
    pub skip_nonce: u8,
    /// Cancel-all market attribute. `None` or `255` leaves the market unrestricted.
    pub cancel_all_market_index: Option<i64>,
    /// Self-trade action; `None` leaves the venue default in force.
    pub self_trade_behavior_mode: Option<LighterSelfTradeBehaviorMode>,
    /// Self-trade account scope; `None` leaves the venue default in force.
    pub self_trade_equality_mode: Option<LighterSelfTradeEqualityMode>,
    /// Order version for a modification. `None` or `0` leaves the version unspecified.
    pub order_version: Option<u64>,
}

impl L2TxAttributes {
    /// Returns true when no attribute contributes to the hash.
    ///
    /// Explicit nil values can still occupy JSON entries. Encoders use only
    /// the body hash when this returns true, matching upstream `IsEmpty`.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.integrator_account_index == 0
            && self.integrator_taker_fee == 0
            && self.integrator_maker_fee == 0
            && self.skip_nonce == 0
            && self
                .cancel_all_market_index
                .is_none_or(|v| v == NIL_MARKET_INDEX)
            && self
                .self_trade_behavior_mode
                .is_none_or(|v| v == LighterSelfTradeBehaviorMode::default())
            && self
                .self_trade_equality_mode
                .is_none_or(|v| v == LighterSelfTradeEqualityMode::default())
            && self.order_version.unwrap_or_default() == 0
    }

    /// Checks attribute count, ranges, and allowed combinations.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The transaction exceeds the attribute limit.
    /// - An attribute is outside its allowed range.
    /// - A nonzero integrator fee has no integrator account index.
    /// - Non-default self-trade modes combine with non-zero integrator fees.
    /// - Reduce behavior combines with master-account equality.
    pub fn validate(&self) -> anyhow::Result<()> {
        let count = usize::from(self.integrator_account_index != 0)
            + usize::from(self.integrator_taker_fee != 0)
            + usize::from(self.integrator_maker_fee != 0)
            + usize::from(self.skip_nonce != 0)
            + usize::from(self.cancel_all_market_index.is_some())
            + usize::from(self.self_trade_behavior_mode.is_some())
            + usize::from(self.self_trade_equality_mode.is_some())
            + usize::from(self.order_version.is_some());
        anyhow::ensure!(
            count <= NB_ATTRIBUTES_PER_TX,
            "Lighter permits at most {NB_ATTRIBUTES_PER_TX} transaction attributes"
        );

        anyhow::ensure!(
            self.integrator_account_index <= MAX_INTEGRATOR_ACCOUNT_INDEX,
            "Lighter integrator account index exceeds {MAX_INTEGRATOR_ACCOUNT_INDEX}"
        );
        anyhow::ensure!(
            self.integrator_taker_fee <= MAX_INTEGRATOR_FEE
                && self.integrator_maker_fee <= MAX_INTEGRATOR_FEE,
            "Lighter integrator fees cannot exceed {MAX_INTEGRATOR_FEE}"
        );
        let has_fees = self.integrator_taker_fee != 0 || self.integrator_maker_fee != 0;
        anyhow::ensure!(
            !has_fees || self.integrator_account_index != 0,
            "Lighter nonzero integrator fees require an integrator account index"
        );
        anyhow::ensure!(
            self.skip_nonce <= 1,
            "Lighter skip_nonce must be 1 when set"
        );

        if let Some(index) = self.cancel_all_market_index {
            anyhow::ensure!(
                (0..1_i64 << 48).contains(&index),
                "invalid Lighter cancel-all market index {index}"
            );
        }

        anyhow::ensure!(
            self.order_version.unwrap_or_default() <= MAX_ORDER_VERSION,
            "Lighter order version exceeds {MAX_ORDER_VERSION}"
        );

        let has_self_trade = self
            .self_trade_behavior_mode
            .is_some_and(|v| v != LighterSelfTradeBehaviorMode::default())
            || self
                .self_trade_equality_mode
                .is_some_and(|v| v != LighterSelfTradeEqualityMode::default());
        anyhow::ensure!(
            !has_self_trade || !has_fees,
            "Lighter self-trade modes cannot combine with non-zero integrator fees"
        );
        anyhow::ensure!(
            self.self_trade_behavior_mode != Some(LighterSelfTradeBehaviorMode::Reduce)
                || self.self_trade_equality_mode
                    != Some(LighterSelfTradeEqualityMode::MasterAccountIndex),
            "Lighter reduce self-trade behavior cannot combine with master-account equality"
        );
        Ok(())
    }

    /// Returns the (type, value) pairs in the same ascending order
    /// `getNormalizedTypes` produces upstream, padded with zeros to
    /// [`NB_ATTRIBUTES_PER_TX`] entries.
    pub(super) fn normalized_pairs(&self) -> [(u8, u64); NB_ATTRIBUTES_PER_TX] {
        let mut filled = [(0_u8, 0_u64); NB_ATTRIBUTES_PER_TX];

        let pairs = self.wire_pairs().filter(|&(kind, value)| {
            let nil = if kind == ATTR_TYPE_CANCEL_ALL_MARKET_INDEX {
                NIL_MARKET_INDEX as u64
            } else {
                0
            };

            value != nil
        });

        for (slot, pair) in filled.iter_mut().zip(pairs) {
            *slot = pair;
        }

        filled
    }

    pub(super) fn wire_pairs(&self) -> impl Iterator<Item = (u8, u64)> {
        let integrator = self.integrator_account_index;
        let taker = u64::from(self.integrator_taker_fee);
        let maker = u64::from(self.integrator_maker_fee);
        let skip_nonce = u64::from(self.skip_nonce);
        [
            (
                ATTR_TYPE_INTEGRATOR_ACCOUNT_INDEX,
                (integrator != 0).then_some(integrator),
            ),
            (
                ATTR_TYPE_INTEGRATOR_TAKER_FEE,
                (taker != 0).then_some(taker),
            ),
            (
                ATTR_TYPE_INTEGRATOR_MAKER_FEE,
                (maker != 0).then_some(maker),
            ),
            (
                ATTR_TYPE_SKIP_NONCE,
                (skip_nonce != 0).then_some(skip_nonce),
            ),
            (
                ATTR_TYPE_CANCEL_ALL_MARKET_INDEX,
                self.cancel_all_market_index.map(|v| v as u64),
            ),
            (
                ATTR_TYPE_SELF_TRADE_BEHAVIOR_MODE,
                self.self_trade_behavior_mode.map(|v| u64::from(v as u8)),
            ),
            (
                ATTR_TYPE_SELF_TRADE_EQUALITY_MODE,
                self.self_trade_equality_mode.map(|v| u64::from(v as u8)),
            ),
            (ATTR_TYPE_ORDER_VERSION, self.order_version),
        ]
        .into_iter()
        .filter_map(|(kind, value)| value.map(|value| (kind, value)))
    }
}

/// Common per-order body fields shared by [`CreateOrderTxInfo`] and [`CreateGroupedOrdersTxInfo`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OrderInfo {
    /// Market identifier in the venue's 64-bit allocation. Legacy markets keep
    /// their range-partitioned ids (perps `0..=254`, spot `2048..=4094`);
    /// markets listed after the September 2026 upgrade take the next free
    /// index from `4095` for either product type.
    pub market_index: i64,
    /// Caller-supplied unique-per-account order index.
    pub client_order_index: i64,
    /// Order size in base-asset ticks.
    pub base_amount: i64,
    /// Limit / trigger price in quote-asset ticks.
    pub price: u32,
    /// `true` for a sell, `false` for a buy. Wire-encoded as `1` or `0`.
    pub is_ask: bool,
    /// Order type discriminant; see `LighterOrderType` for the mapping.
    pub order_type: u8,
    /// Time-in-force discriminant; see `LighterTimeInForce` for the mapping.
    pub time_in_force: u8,
    /// `true` for a reduce-only order. Wire-encoded as `1` or `0`.
    pub reduce_only: bool,
    /// Trigger price for stop / take-profit variants; `0` when unused.
    pub trigger_price: u32,
    /// Order expiry in milliseconds; `0` for IOC, `-1` for the venue default.
    pub order_expiry: i64,
}

impl OrderInfo {
    fn append_body_elements(&self, elems: &mut Vec<Fp>) {
        elems.push(field_from_i64(self.market_index));
        elems.push(field_from_i64(self.client_order_index));
        elems.push(field_from_i64(self.base_amount));
        elems.push(field_from_u32(self.price));
        elems.push(field_from_u8(u8::from(self.is_ask)));
        elems.push(field_from_u8(self.order_type));
        elems.push(field_from_u8(self.time_in_force));
        elems.push(field_from_u8(u8::from(self.reduce_only)));
        elems.push(field_from_u32(self.trigger_price));
        elems.push(field_from_i64(self.order_expiry));
    }
}

/// Common context wrapping a tx body: account, key, nonce, expiry.
///
/// Lighter's hash preamble starts with `(chain_id, tx_type, nonce, expired_at)`
/// followed by the body fields. The wrapper avoids repeating the preamble in
/// every tx struct.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TxContext {
    /// L2 account index of the signer.
    pub account_index: i64,
    /// API key index registered for this account (`0..=254`).
    pub api_key_index: u8,
    /// Lighter L2 sequence number. Reset only via the sequencer's reset rules.
    pub nonce: i64,
    /// Tx expiry in milliseconds; rejected if the sequencer sees it past wall.
    pub expired_at: i64,
}

/// Marker trait every signed L2 transaction implements.
///
/// The hash preimage is `[chain_id, tx_type, nonce, expired_at, account_index,
/// api_key_index, ...body]`. Implementations are responsible for appending the
/// per-type body elements after the preamble.
pub trait LighterTx {
    /// L2 transaction type discriminant emitted on the wire.
    fn tx_type(&self) -> LighterTxType;

    /// Common preamble fields.
    fn context(&self) -> TxContext;

    /// Per-transaction attributes; defaults to an empty set.
    fn attributes(&self) -> L2TxAttributes {
        L2TxAttributes::default()
    }

    /// Returns the transaction attributes after checking the signing contract.
    ///
    /// # Errors
    ///
    /// Returns an error if the attributes violate venue restrictions.
    fn validated_attributes(&self) -> anyhow::Result<L2TxAttributes> {
        let attributes = self.attributes();
        attributes.validate()?;
        Ok(attributes)
    }

    /// Append the body field elements after the preamble. Caller pushes the
    /// preamble; implementations push the body in the upstream-fixed order.
    fn push_body_elements(&self, elems: &mut Vec<Fp>);

    /// Build the full hash preimage `[preamble || body]` ready to feed to
    /// `hash_to_quintic_extension`.
    fn hash_elements(&self, chain_id: u32) -> Vec<Fp> {
        let ctx = self.context();
        let mut elems = Vec::with_capacity(16);
        elems.push(field_from_u32(chain_id));
        elems.push(field_from_u8(self.tx_type() as u8));
        elems.push(field_from_i64(ctx.nonce));
        elems.push(field_from_i64(ctx.expired_at));
        elems.push(field_from_i64(ctx.account_index));
        elems.push(field_from_u8(ctx.api_key_index));
        self.push_body_elements(&mut elems);
        elems
    }
}

/// `CreateOrder` (`tx_type = 14`) - submits a new order to the sequencer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CreateOrderTxInfo {
    /// Common preamble fields.
    pub context: TxContext,
    /// Order body.
    pub order: OrderInfo,
    /// L2 attributes.
    pub attributes: L2TxAttributes,
}

impl LighterTx for CreateOrderTxInfo {
    fn tx_type(&self) -> LighterTxType {
        LighterTxType::CreateOrder
    }

    fn context(&self) -> TxContext {
        self.context
    }

    fn attributes(&self) -> L2TxAttributes {
        self.attributes
    }

    fn push_body_elements(&self, elems: &mut Vec<Fp>) {
        self.order.append_body_elements(elems);
    }
}

/// `CreateGroupedOrders` (`tx_type = 28`): creates native OTO, OCO, or OTOCO relationships.
///
/// Orders are hashed individually and compressed in submission order. OTO and OTOCO put
/// the parent first and submit reduce-only children with zero base amount.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CreateGroupedOrdersTxInfo {
    /// Common preamble fields.
    pub context: TxContext,
    /// Native venue relationship.
    pub grouping_type: LighterGroupingType,
    /// Order bodies, with the parent first for OTO and OTOCO.
    pub orders: Vec<OrderInfo>,
    /// L2 attributes.
    pub attributes: L2TxAttributes,
}

impl LighterTx for CreateGroupedOrdersTxInfo {
    fn tx_type(&self) -> LighterTxType {
        LighterTxType::CreateGroupedOrders
    }

    fn context(&self) -> TxContext {
        self.context
    }

    fn attributes(&self) -> L2TxAttributes {
        self.attributes
    }

    fn push_body_elements(&self, elems: &mut Vec<Fp>) {
        elems.push(field_from_u8(self.grouping_type as u8));
        let mut aggregate = [Fp::ZERO; HASH_OUT];

        for (index, order) in self.orders.iter().enumerate() {
            let mut body = Vec::with_capacity(10);
            order.append_body_elements(&mut body);
            let digest = hash_no_pad(&body);
            aggregate = if index == 0 {
                digest
            } else {
                hash_two_to_one(aggregate, digest)
            };
        }

        elems.extend_from_slice(&aggregate);
    }
}

/// `CancelOrder` (`tx_type = 15`): cancels a single live order by index.
///
/// `CancelOrder` only accepts the `skip_nonce` L2 attribute.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CancelOrderTxInfo {
    /// Common preamble fields.
    pub context: TxContext,
    /// Market the order lives on.
    pub market_index: i64,
    /// Either the venue's order index or the caller's client order index.
    pub index: i64,
    /// `1` to instruct the sequencer to skip nonce bookkeeping for this tx.
    pub skip_nonce: u8,
}

impl LighterTx for CancelOrderTxInfo {
    fn tx_type(&self) -> LighterTxType {
        LighterTxType::CancelOrder
    }

    fn context(&self) -> TxContext {
        self.context
    }

    fn attributes(&self) -> L2TxAttributes {
        L2TxAttributes {
            skip_nonce: self.skip_nonce,
            ..Default::default()
        }
    }

    fn push_body_elements(&self, elems: &mut Vec<Fp>) {
        elems.push(field_from_i64(self.market_index));
        elems.push(field_from_i64(self.index));
    }
}

/// `ModifyOrder` (`tx_type = 17`) - amends size / price on a live order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ModifyOrderTxInfo {
    /// Common preamble fields.
    pub context: TxContext,
    /// Market the order lives on.
    pub market_index: i64,
    /// Either the venue's order index or the caller's client order index.
    pub index: i64,
    /// Replacement size in base-asset ticks.
    pub base_amount: i64,
    /// Replacement limit price in quote-asset ticks.
    pub price: u32,
    /// Replacement trigger price (`0` to clear).
    pub trigger_price: u32,
    /// L2 attributes.
    pub attributes: L2TxAttributes,
}

impl LighterTx for ModifyOrderTxInfo {
    fn tx_type(&self) -> LighterTxType {
        LighterTxType::ModifyOrder
    }

    fn context(&self) -> TxContext {
        self.context
    }

    fn attributes(&self) -> L2TxAttributes {
        self.attributes
    }

    fn push_body_elements(&self, elems: &mut Vec<Fp>) {
        elems.push(field_from_i64(self.market_index));
        elems.push(field_from_i64(self.index));
        elems.push(field_from_i64(self.base_amount));
        elems.push(field_from_u32(self.price));
        elems.push(field_from_u32(self.trigger_price));
    }
}

/// `ApproveIntegrator` (`tx_type = 45`): approves an integrator account index.
///
/// The upstream FFI wrapper for this tx kind passes only the `skip_nonce` L2
/// attribute.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ApproveIntegratorTxInfo {
    /// Common preamble fields.
    pub context: TxContext,
    /// Integrator account index to approve.
    pub integrator_account_index: i64,
    /// Maximum perps taker fee the integrator may charge.
    pub max_perps_taker_fee: u32,
    /// Maximum perps maker fee the integrator may charge.
    pub max_perps_maker_fee: u32,
    /// Maximum spot taker fee the integrator may charge.
    pub max_spot_taker_fee: u32,
    /// Maximum spot maker fee the integrator may charge.
    pub max_spot_maker_fee: u32,
    /// Approval expiry in milliseconds; `0` revokes.
    pub approval_expiry: i64,
    /// `1` to instruct the sequencer to skip nonce bookkeeping for this tx.
    pub skip_nonce: u8,
}

impl LighterTx for ApproveIntegratorTxInfo {
    fn tx_type(&self) -> LighterTxType {
        LighterTxType::ApproveIntegrator
    }

    fn context(&self) -> TxContext {
        self.context
    }

    fn attributes(&self) -> L2TxAttributes {
        L2TxAttributes {
            skip_nonce: self.skip_nonce,
            ..Default::default()
        }
    }

    fn push_body_elements(&self, elems: &mut Vec<Fp>) {
        elems.push(field_from_i64(self.integrator_account_index));
        elems.push(field_from_u32(self.max_perps_taker_fee));
        elems.push(field_from_u32(self.max_perps_maker_fee));
        elems.push(field_from_u32(self.max_spot_taker_fee));
        elems.push(field_from_u32(self.max_spot_maker_fee));
        elems.push(field_from_i64(self.approval_expiry));
    }
}

/// `CancelAllOrders` (`tx_type = 16`): account-wide cancel directive.
///
/// Body fields mirror the `SignCancelAllOrders(int cTimeInForce, long long
/// int cTime, ...)` FFI signature in the upstream cgo header. `time_in_force`
/// is one of [`crate::common::enums::LighterCancelAllTimeInForce`] (Immediate,
/// Scheduled, `AbortScheduled`); `scheduled_time_ms` is the wall-clock instant
/// the sequencer should fire the cancel at, in milliseconds (ignored for
/// `Immediate`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CancelAllOrdersTxInfo {
    /// Common preamble fields.
    pub context: TxContext,
    /// Cancel scheduling discriminant (`Immediate`, `Scheduled`, `AbortScheduled`).
    pub time_in_force: u8,
    /// Scheduled fire time in milliseconds. `0` for `Immediate`.
    pub scheduled_time_ms: i64,
    /// `1` to instruct the sequencer to skip nonce bookkeeping for this tx.
    pub skip_nonce: u8,
    /// Market selector for immediate cancellation. `None` or `255` selects all markets.
    pub cancel_all_market_index: Option<i64>,
}

impl LighterTx for CancelAllOrdersTxInfo {
    fn tx_type(&self) -> LighterTxType {
        LighterTxType::CancelAllOrders
    }

    fn context(&self) -> TxContext {
        self.context
    }

    fn attributes(&self) -> L2TxAttributes {
        L2TxAttributes {
            skip_nonce: self.skip_nonce,
            cancel_all_market_index: self
                .cancel_all_market_index
                .filter(|&index| index != NIL_MARKET_INDEX),
            ..Default::default()
        }
    }

    fn validated_attributes(&self) -> anyhow::Result<L2TxAttributes> {
        let attributes = self.attributes();
        attributes.validate()?;
        anyhow::ensure!(
            self.time_in_force == LighterCancelAllTimeInForce::Immediate as u8
                || self
                    .cancel_all_market_index
                    .is_none_or(|index| index == NIL_MARKET_INDEX),
            "Lighter market-filtered cancel-all requires immediate cancellation"
        );
        Ok(attributes)
    }

    fn push_body_elements(&self, elems: &mut Vec<Fp>) {
        elems.push(field_from_u8(self.time_in_force));
        elems.push(field_from_i64(self.scheduled_time_ms));
    }
}

/// `UpdateLeverage` (`tx_type = 20`): change leverage / margin mode for a market.
///
/// Body fields mirror the upstream `txtypes.L2UpdateLeverageTxInfo` Go
/// struct: `MarketIndex` (64-bit venue allocation),
/// `InitialMarginFraction uint16`, `MarginMode uint8`.
/// `initial_margin_fraction` is in 1e-4 ticks
/// (`500` = 5% initial margin = 20x leverage), capped at the venue's
/// `MarginFractionTick = 10_000`. `margin_mode` is
/// [`crate::common::enums::LighterPositionMarginMode`] (`Cross`, `Isolated`).
///
/// Like [`CancelAllOrdersTxInfo`], only `skip_nonce` is carried.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UpdateLeverageTxInfo {
    /// Common preamble fields.
    pub context: TxContext,
    /// Market the change applies to.
    pub market_index: i64,
    /// Initial margin fraction in 1e-4 ticks; `500` = 5% = 20x leverage.
    pub initial_margin_fraction: u16,
    /// Margin-mode discriminant (`Cross`, `Isolated`).
    pub margin_mode: u8,
    /// `1` to instruct the sequencer to skip nonce bookkeeping for this tx.
    pub skip_nonce: u8,
}

impl LighterTx for UpdateLeverageTxInfo {
    fn tx_type(&self) -> LighterTxType {
        LighterTxType::UpdateLeverage
    }

    fn context(&self) -> TxContext {
        self.context
    }

    fn attributes(&self) -> L2TxAttributes {
        L2TxAttributes {
            skip_nonce: self.skip_nonce,
            ..Default::default()
        }
    }

    fn push_body_elements(&self, elems: &mut Vec<Fp>) {
        elems.push(field_from_i64(self.market_index));
        elems.push(field_from_u16(self.initial_margin_fraction));
        elems.push(field_from_u8(self.margin_mode));
    }
}

#[inline]
fn field_from_u8(v: u8) -> Fp {
    Fp::from_u64_reduce(u64::from(v))
}

#[inline]
fn field_from_u16(v: u16) -> Fp {
    Fp::from_u64_reduce(u64::from(v))
}

#[inline]
fn field_from_u32(v: u32) -> Fp {
    Fp::from_u64_reduce(u64::from(v))
}

// Negative values reach the field via Go's `GoldilocksField(int64)` cast,
// which reinterprets the bit pattern as `uint64`; reproduce that here so the
// preimage stays byte-equal with what the upstream signer hashes for any
// negative tx-info field (e.g. nil-flag sentinels like `OrderExpiry = -1`).
#[inline]
fn field_from_i64(v: i64) -> Fp {
    Fp::from_u64_reduce(v as u64)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use rstest::rstest;

    use super::*;

    fn ctx() -> TxContext {
        TxContext {
            account_index: 12_345,
            api_key_index: 5,
            nonce: 7,
            expired_at: 1_777_804_395_089,
        }
    }

    #[rstest]
    fn create_order_preamble_then_body() {
        let tx = CreateOrderTxInfo {
            context: ctx(),
            order: OrderInfo {
                market_index: 0,
                client_order_index: 123,
                base_amount: 1_000,
                price: 405_000,
                is_ask: true,
                order_type: 0,
                time_in_force: 1,
                reduce_only: false,
                trigger_price: 0,
                order_expiry: 1_735_689_600_000,
            },
            attributes: L2TxAttributes::default(),
        };

        let elems = tx.hash_elements(300);

        // The full 16-element preimage is asserted explicitly so a body-order
        // mutation fails this test independently of the oracle hash equality.
        let expected = [
            field_from_u32(300),               // chain_id
            field_from_u8(14),                 // tx_type
            field_from_i64(7),                 // nonce
            field_from_i64(1_777_804_395_089), // expired_at
            field_from_i64(12_345),            // account_index
            field_from_u8(5),                  // api_key_index
            field_from_i64(0),                 // market_index
            field_from_i64(123),               // client_order_index
            field_from_i64(1_000),             // base_amount
            field_from_u32(405_000),           // price
            field_from_u8(1),                  // is_ask (true -> 1)
            field_from_u8(0),                  // order_type
            field_from_u8(1),                  // time_in_force
            field_from_u8(0),                  // reduce_only (false -> 0)
            field_from_u32(0),                 // trigger_price
            field_from_i64(1_735_689_600_000), // order_expiry
        ];

        assert_eq!(elems.as_slice(), expected.as_slice());
    }

    #[rstest]
    fn create_order_preimage_encodes_widened_market_index() {
        let tx = CreateOrderTxInfo {
            context: ctx(),
            order: OrderInfo {
                market_index: 40_000,
                client_order_index: 123,
                base_amount: 1_000,
                price: 405_000,
                is_ask: true,
                order_type: 0,
                time_in_force: 1,
                reduce_only: false,
                trigger_price: 0,
                order_expiry: 1_735_689_600_000,
            },
            attributes: L2TxAttributes::default(),
        };

        let elems = tx.hash_elements(300);

        assert_eq!(elems.len(), 16);
        assert_eq!(elems[6], Fp::from_u64_reduce(40_000));
    }

    #[rstest]
    fn cancel_order_preamble_then_body() {
        let tx = CancelOrderTxInfo {
            context: ctx(),
            market_index: 0,
            index: 123,
            skip_nonce: 0,
        };

        let elems = tx.hash_elements(300);

        let expected = [
            field_from_u32(300),               // chain_id
            field_from_u8(15),                 // tx_type (CancelOrder)
            field_from_i64(7),                 // nonce
            field_from_i64(1_777_804_395_089), // expired_at
            field_from_i64(12_345),            // account_index
            field_from_u8(5),                  // api_key_index
            field_from_i64(0),                 // market_index
            field_from_i64(123),               // index
        ];

        assert_eq!(elems.as_slice(), expected.as_slice());
    }

    #[rstest]
    fn modify_order_preamble_then_body() {
        let tx = ModifyOrderTxInfo {
            context: ctx(),
            market_index: 0,
            index: 123,
            base_amount: 1_100,
            price: 410_000,
            trigger_price: 0,
            attributes: L2TxAttributes::default(),
        };

        let elems = tx.hash_elements(300);

        let expected = [
            field_from_u32(300),               // chain_id
            field_from_u8(17),                 // tx_type (ModifyOrder)
            field_from_i64(7),                 // nonce
            field_from_i64(1_777_804_395_089), // expired_at
            field_from_i64(12_345),            // account_index
            field_from_u8(5),                  // api_key_index
            field_from_i64(0),                 // market_index
            field_from_i64(123),               // index
            field_from_i64(1_100),             // base_amount
            field_from_u32(410_000),           // price
            field_from_u32(0),                 // trigger_price
        ];

        assert_eq!(elems.as_slice(), expected.as_slice());
    }

    #[rstest]
    fn approve_integrator_preamble_then_body() {
        let tx = ApproveIntegratorTxInfo {
            context: ctx(),
            integrator_account_index: 723_813,
            max_perps_taker_fee: 500,
            max_perps_maker_fee: 200,
            max_spot_taker_fee: 600,
            max_spot_maker_fee: 300,
            approval_expiry: 1_780_000_000_000,
            skip_nonce: 0,
        };

        let elems = tx.hash_elements(300);

        let expected = [
            field_from_u32(300),               // chain_id
            field_from_u8(45),                 // tx_type (ApproveIntegrator)
            field_from_i64(7),                 // nonce
            field_from_i64(1_777_804_395_089), // expired_at
            field_from_i64(12_345),            // account_index
            field_from_u8(5),                  // api_key_index
            field_from_i64(723_813),           // integrator_account_index
            field_from_u32(500),               // max_perps_taker_fee
            field_from_u32(200),               // max_perps_maker_fee
            field_from_u32(600),               // max_spot_taker_fee
            field_from_u32(300),               // max_spot_maker_fee
            field_from_i64(1_780_000_000_000), // approval_expiry
        ];

        assert_eq!(elems.as_slice(), expected.as_slice());
    }

    #[rstest]
    #[case::immediate(0, 0)]
    #[case::scheduled(1, 1_800_000_000_000)]
    #[case::abort_scheduled(2, 0)]
    fn cancel_all_orders_preamble_then_body(
        #[case] time_in_force: u8,
        #[case] scheduled_time_ms: i64,
    ) {
        let tx = CancelAllOrdersTxInfo {
            context: ctx(),
            time_in_force,
            scheduled_time_ms,
            skip_nonce: 0,
            cancel_all_market_index: None,
        };

        let elems = tx.hash_elements(300);

        let expected = [
            field_from_u32(300),               // chain_id
            field_from_u8(16),                 // tx_type (CancelAllOrders)
            field_from_i64(7),                 // nonce
            field_from_i64(1_777_804_395_089), // expired_at
            field_from_i64(12_345),            // account_index
            field_from_u8(5),                  // api_key_index
            field_from_u8(time_in_force),      // time_in_force
            field_from_i64(scheduled_time_ms), // scheduled_time_ms
        ];

        assert_eq!(elems.as_slice(), expected.as_slice());
    }

    #[rstest]
    #[case::cross(0)]
    #[case::isolated(1)]
    fn update_leverage_preamble_then_body(#[case] margin_mode: u8) {
        let tx = UpdateLeverageTxInfo {
            context: ctx(),
            market_index: 3,
            initial_margin_fraction: 500, // 5% = 20x
            margin_mode,
            skip_nonce: 0,
        };

        let elems = tx.hash_elements(300);

        let expected = [
            field_from_u32(300),               // chain_id
            field_from_u8(20),                 // tx_type (UpdateLeverage)
            field_from_i64(7),                 // nonce
            field_from_i64(1_777_804_395_089), // expired_at
            field_from_i64(12_345),            // account_index
            field_from_u8(5),                  // api_key_index
            field_from_i64(3),                 // market_index
            field_from_u16(500),               // initial_margin_fraction
            field_from_u8(margin_mode),        // margin_mode
        ];

        assert_eq!(elems.as_slice(), expected.as_slice());
    }

    #[rstest]
    #[case::default(L2TxAttributes::default(), true)]
    #[case::integrator_account_only(
        L2TxAttributes { integrator_account_index: 1, ..Default::default() },
        false,
    )]
    #[case::taker_fee_only(
        L2TxAttributes { integrator_taker_fee: 1, ..Default::default() },
        false,
    )]
    #[case::maker_fee_only(
        L2TxAttributes { integrator_maker_fee: 1, ..Default::default() },
        false,
    )]
    #[case::skip_nonce_only(
        L2TxAttributes { skip_nonce: 1, ..Default::default() },
        false,
    )]
    fn attributes_is_empty_truth_table(#[case] attrs: L2TxAttributes, #[case] expected: bool) {
        assert_eq!(attrs.is_empty(), expected);
    }

    #[rstest]
    #[case::all_empty(L2TxAttributes::default(), [(0, 0); NB_ATTRIBUTES_PER_TX])]
    #[case::skip_only(
        L2TxAttributes { skip_nonce: 1, ..Default::default() },
        [(4, 1), (0, 0), (0, 0), (0, 0)],
    )]
    #[case::all_set(
        L2TxAttributes {
            integrator_account_index: 100,
            integrator_taker_fee: 50,
            integrator_maker_fee: 20,
            skip_nonce: 1,
            ..Default::default()
        },
        [(1, 100), (2, 50), (3, 20), (4, 1)],
    )]
    #[case::sparse_with_padding(
        L2TxAttributes {
            integrator_account_index: 723_813,
            integrator_taker_fee: 0,
            integrator_maker_fee: 100,
            skip_nonce: 0,
            ..Default::default()
        },
        [(1, 723_813), (3, 100), (0, 0), (0, 0)],
    )]
    #[case::account_and_skip_only(
        L2TxAttributes {
            integrator_account_index: 7,
            integrator_maker_fee: 9,
            ..Default::default()
        },
        [(1, 7), (3, 9), (0, 0), (0, 0)],
    )]
    fn normalized_pairs_truth_table(
        #[case] attrs: L2TxAttributes,
        #[case] expected: [(u8, u64); NB_ATTRIBUTES_PER_TX],
    ) {
        assert_eq!(attrs.normalized_pairs(), expected);
    }

    #[rstest]
    #[case::empty(0, 0, 0, 0, None)]
    #[case::minimum_index(1, 0, 0, 0, None)]
    #[case::all_maxima(281_474_976_710_654, 1_000_000, 1_000_000, 1, None)]
    #[case::excess_index(
        281_474_976_710_655,
        0,
        0,
        0,
        Some("Lighter integrator account index exceeds 281474976710654")
    )]
    #[case::excess_taker_fee(
        1,
        1_000_001,
        0,
        0,
        Some("Lighter integrator fees cannot exceed 1000000")
    )]
    #[case::excess_maker_fee(
        1,
        0,
        1_000_001,
        0,
        Some("Lighter integrator fees cannot exceed 1000000")
    )]
    #[case::taker_without_index(
        0,
        1,
        0,
        0,
        Some("Lighter nonzero integrator fees require an integrator account index")
    )]
    #[case::maker_without_index(
        0,
        0,
        1,
        0,
        Some("Lighter nonzero integrator fees require an integrator account index")
    )]
    #[case::invalid_skip_nonce(0, 0, 0, 2, Some("Lighter skip_nonce must be 1 when set"))]
    fn attribute_validation_boundaries(
        #[case] integrator_account_index: u64,
        #[case] integrator_taker_fee: u32,
        #[case] integrator_maker_fee: u32,
        #[case] skip_nonce: u8,
        #[case] expected_error: Option<&str>,
    ) {
        let attrs = L2TxAttributes {
            integrator_account_index,
            integrator_taker_fee,
            integrator_maker_fee,
            skip_nonce,
            ..Default::default()
        };

        assert_eq!(
            attrs.validate().err().map(|e| e.to_string()).as_deref(),
            expected_error
        );
    }

    #[rstest]
    #[case::market_zero(Some(0), [(5, 0), (0, 0), (0, 0), (0, 0)], false)]
    #[case::market_other(Some(4098), [(5, 4098), (0, 0), (0, 0), (0, 0)], false)]
    #[case::market_nil(Some(255), [(0, 0); NB_ATTRIBUTES_PER_TX], true)]
    #[case::market_absent(None, [(0, 0); NB_ATTRIBUTES_PER_TX], true)]
    fn cancel_all_market_attribute_normalization(
        #[case] index: Option<i64>,
        #[case] expected: [(u8, u64); NB_ATTRIBUTES_PER_TX],
        #[case] empty: bool,
    ) {
        let attrs = L2TxAttributes {
            cancel_all_market_index: index,
            ..Default::default()
        };

        assert_eq!(attrs.normalized_pairs(), expected);
        assert_eq!(attrs.is_empty(), empty);
    }

    #[rstest]
    #[case(-1)]
    #[case(1_i64 << 48)]
    fn cancel_all_market_attribute_rejects_out_of_range(#[case] index: i64) {
        let attrs = L2TxAttributes {
            cancel_all_market_index: Some(index),
            ..Default::default()
        };

        assert_eq!(
            attrs.validate().unwrap_err().to_string(),
            format!("invalid Lighter cancel-all market index {index}")
        );
    }

    #[rstest]
    #[case(
        LighterSelfTradeBehaviorMode::ExpireMaker,
        LighterSelfTradeEqualityMode::AccountIndex,
        true
    )]
    #[case(
        LighterSelfTradeBehaviorMode::ExpireMaker,
        LighterSelfTradeEqualityMode::MasterAccountIndex,
        true
    )]
    #[case(
        LighterSelfTradeBehaviorMode::ExpireTaker,
        LighterSelfTradeEqualityMode::AccountIndex,
        true
    )]
    #[case(
        LighterSelfTradeBehaviorMode::ExpireTaker,
        LighterSelfTradeEqualityMode::MasterAccountIndex,
        true
    )]
    #[case(
        LighterSelfTradeBehaviorMode::CancelBoth,
        LighterSelfTradeEqualityMode::AccountIndex,
        true
    )]
    #[case(
        LighterSelfTradeBehaviorMode::CancelBoth,
        LighterSelfTradeEqualityMode::MasterAccountIndex,
        true
    )]
    #[case(
        LighterSelfTradeBehaviorMode::Reduce,
        LighterSelfTradeEqualityMode::AccountIndex,
        true
    )]
    #[case(
        LighterSelfTradeBehaviorMode::Reduce,
        LighterSelfTradeEqualityMode::MasterAccountIndex,
        false
    )]
    fn self_trade_attribute_combinations(
        #[case] behavior: LighterSelfTradeBehaviorMode,
        #[case] equality: LighterSelfTradeEqualityMode,
        #[case] valid: bool,
    ) {
        let attrs = L2TxAttributes {
            integrator_account_index: 723_813,
            self_trade_behavior_mode: Some(behavior),
            self_trade_equality_mode: Some(equality),
            ..Default::default()
        };

        assert_eq!(attrs.validate().is_ok(), valid);
    }

    #[rstest]
    #[case::taker(17, 0)]
    #[case::maker(0, 29)]
    fn self_trade_attribute_rejects_nonzero_fees(
        #[case] taker: u32,
        #[case] maker: u32,
        #[values(false, true)] equality_only: bool,
    ) {
        let attrs = L2TxAttributes {
            integrator_account_index: 723_813,
            integrator_taker_fee: taker,
            integrator_maker_fee: maker,
            self_trade_behavior_mode: (!equality_only)
                .then_some(LighterSelfTradeBehaviorMode::ExpireTaker),
            self_trade_equality_mode: equality_only
                .then_some(LighterSelfTradeEqualityMode::MasterAccountIndex),
            ..Default::default()
        };

        assert_eq!(
            attrs.validate().unwrap_err().to_string(),
            "Lighter self-trade modes cannot combine with non-zero integrator fees"
        );
    }

    #[rstest]
    fn attribute_capacity_counts_explicit_defaults() {
        let attrs = L2TxAttributes {
            integrator_account_index: 723_813,
            skip_nonce: 1,
            cancel_all_market_index: Some(255),
            self_trade_behavior_mode: Some(LighterSelfTradeBehaviorMode::ExpireMaker),
            self_trade_equality_mode: Some(LighterSelfTradeEqualityMode::AccountIndex),
            ..Default::default()
        };

        assert_eq!(
            attrs.validate().unwrap_err().to_string(),
            "Lighter permits at most 4 transaction attributes"
        );
    }

    #[rstest]
    fn self_trade_normalization_preserves_attribute_order() {
        let attrs = L2TxAttributes {
            integrator_account_index: 723_813,
            skip_nonce: 1,
            self_trade_behavior_mode: Some(LighterSelfTradeBehaviorMode::CancelBoth),
            self_trade_equality_mode: Some(LighterSelfTradeEqualityMode::MasterAccountIndex),
            ..Default::default()
        };

        assert_eq!(
            attrs.normalized_pairs(),
            [(1, 723_813), (4, 1), (6, 2), (7, 1)]
        );
    }

    #[rstest]
    fn negative_int_field_matches_go_cast() {
        // Go's `GoldilocksField(int64(-1))` reinterprets bits to `u64::MAX`;
        // our constructor goes through the same cast, then reduces.
        let from_neg_one = field_from_i64(-1);
        let from_u64_max = Fp::from_u64_reduce(u64::MAX);
        assert_eq!(from_neg_one, from_u64_max);
    }

    proptest! {
        /// `field_from_i64` matches the bit-cast `as u64` lift through
        /// `Fp::from_u64_reduce` for any signed input.
        #[rstest]
        fn prop_field_from_i64_matches_u64_cast(v in any::<i64>()) {
            prop_assert_eq!(field_from_i64(v), Fp::from_u64_reduce(v as u64));
        }
    }
}
