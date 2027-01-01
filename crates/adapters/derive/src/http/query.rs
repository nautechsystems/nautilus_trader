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

//! Typed JSON-RPC params for Derive private execution endpoints.

use std::collections::HashSet;

use alloy::signers::local::PrivateKeySigner;
use alloy_primitives::{Address, B256, U256};
use anyhow::Context;
use nautilus_core::{
    serialization::{
        deserialize_decimal, deserialize_optional_decimal, serialize_decimal_as_str,
        serialize_optional_decimal_as_str,
    },
    string::secret::SecretString,
};
use nautilus_model::{
    events::OrderDeniedReason,
    orders::{Order, OrderAny},
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use ustr::Ustr;

use crate::{
    common::{
        consts::DERIVE_NAUTILUS_REFERRAL_CODE,
        enums::{
            DeriveOrderSide, DeriveOrderType, DeriveTimeInForce, DeriveTriggerPriceType,
            DeriveTriggerType,
        },
        parse::{
            order_side_to_derive, order_type_to_derive, time_in_force_to_derive,
            trigger_order_type_to_derive, trigger_price_type_to_derive, trigger_type_to_derive,
        },
    },
    http::{
        error::{DeriveHttpError, Result as HttpResult},
        models::{DeriveInstrument, DerivePaginationInfo},
    },
    signing::{
        eip712::{ActionContext, SignedAction},
        modules::{ModuleData, trade::TradeModuleData},
        nonce::{deserialize_nonce, serialize_nonce},
    },
};

/// Signed EIP-712 envelope shared by `private/order` and `private/replace`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct DeriveSignedEnvelope {
    /// Owning subaccount identifier.
    pub subaccount_id: u64,
    /// Per-action UNIX nanosecond nonce, encoded as a decimal string.
    #[serde(
        serialize_with = "serialize_nonce",
        deserialize_with = "deserialize_nonce"
    )]
    pub nonce: u64,
    /// Session-key signer address.
    pub signer: String,
    /// Signature expiry in UNIX seconds.
    pub signature_expiry_sec: i64,
    /// 65-byte EIP-712 signature as `0x`-prefixed hex.
    pub signature: SecretString,
}

impl DeriveSignedEnvelope {
    #[must_use]
    pub fn from_signed_action<M: ModuleData>(action: &SignedAction<'_, M>) -> Self {
        Self {
            subaccount_id: action.subaccount_id(),
            nonce: action.nonce(),
            signer: format!("{:?}", action.signer_address()),
            signature_expiry_sec: action.signature_expiry_sec(),
            signature: SecretString::from(action.signature_hex()),
        }
    }
}

/// Params for `private/order`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct DeriveOrderParams {
    /// Signed action envelope.
    #[serde(flatten)]
    pub envelope: DeriveSignedEnvelope,
    /// Canonical Derive instrument name.
    pub instrument_name: Ustr,
    /// Order side.
    pub direction: DeriveOrderSide,
    /// Order type.
    pub order_type: DeriveOrderType,
    /// Time-in-force.
    pub time_in_force: DeriveTimeInForce,
    /// Signed limit price.
    #[serde(
        serialize_with = "serialize_decimal_as_str",
        deserialize_with = "deserialize_decimal"
    )]
    pub limit_price: Decimal,
    /// Signed order amount.
    #[serde(
        serialize_with = "serialize_decimal_as_str",
        deserialize_with = "deserialize_decimal"
    )]
    pub amount: Decimal,
    /// Signed per-contract fee cap.
    #[serde(
        serialize_with = "serialize_decimal_as_str",
        deserialize_with = "deserialize_decimal"
    )]
    pub max_fee: Decimal,
    /// User label, mapped from Nautilus client order id.
    pub label: String,
    /// Nautilus referral code.
    pub referral_code: String,
    /// Reduce-only flag, omitted unless set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reduce_only: Option<bool>,
    /// MMP flag, omitted unless set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mmp: Option<bool>,
    /// Trigger price for `private/order`; omitted for normal orders.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_optional_decimal_as_str",
        deserialize_with = "deserialize_optional_decimal"
    )]
    pub trigger_price: Option<Decimal>,
    /// Trigger price source for `private/order`; omitted for normal orders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_price_type: Option<DeriveTriggerPriceType>,
    /// Trigger side for `private/order`; omitted for normal orders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_type: Option<DeriveTriggerType>,
}

/// Trigger order params for `private/order`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct DeriveTriggerOrderParams {
    /// New signed trigger order body.
    #[serde(flatten)]
    pub order: DeriveOrderParams,
    /// Legacy connection id; omitted from v3 requests.
    #[serde(skip)]
    pub conn_id: String,
    /// Legacy client-supplied venue id; omitted from v3 requests.
    #[serde(skip)]
    pub order_id: String,
}

/// Params for `private/replace`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct DeriveReplaceParams {
    /// New signed order body.
    #[serde(flatten)]
    pub order: DeriveOrderParams,
    /// Venue order id to atomically cancel.
    pub order_id_to_cancel: String,
    /// Exact current-leg fill ceiling; Derive rejects the replace if fills exceed it.
    /// See <https://docs.derive.xyz/trading/order-types#replace-atomic-cancel-+-replace>.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_optional_decimal_as_str",
        deserialize_with = "deserialize_optional_decimal"
    )]
    pub expected_filled_amount: Option<Decimal>,
}

/// Params for `private/cancel_trigger_order`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct DeriveCancelTriggerOrderParams {
    /// Owning subaccount identifier.
    pub subaccount_id: u64,
    /// Venue order id.
    pub order_id: String,
}

impl DeriveCancelTriggerOrderParams {
    #[must_use]
    pub fn new(subaccount_id: u64, order_id: impl Into<String>) -> Self {
        Self {
            subaccount_id,
            order_id: order_id.into(),
        }
    }
}

/// Params for `private/cancel`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct DeriveCancelParams {
    /// Owning subaccount identifier.
    pub subaccount_id: u64,
    /// Canonical Derive instrument name.
    pub instrument_name: Ustr,
    /// Venue order id.
    pub order_id: String,
}

impl DeriveCancelParams {
    #[must_use]
    pub fn new(
        subaccount_id: u64,
        instrument_name: impl Into<Ustr>,
        order_id: impl Into<String>,
    ) -> Self {
        Self {
            subaccount_id,
            instrument_name: instrument_name.into(),
            order_id: order_id.into(),
        }
    }
}

/// Params for `private/cancel_by_instrument`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct DeriveCancelByInstrumentParams {
    /// Owning subaccount identifier.
    pub subaccount_id: u64,
    /// Canonical Derive instrument name.
    pub instrument_name: Ustr,
}

impl DeriveCancelByInstrumentParams {
    #[must_use]
    pub fn new(subaccount_id: u64, instrument_name: impl Into<Ustr>) -> Self {
        Self {
            subaccount_id,
            instrument_name: instrument_name.into(),
        }
    }
}

/// Params for `private/cancel_all`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct DeriveCancelAllParams {
    /// Owning subaccount identifier.
    pub subaccount_id: u64,
    /// Optional instrument scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instrument_name: Option<Ustr>,
}

impl DeriveCancelAllParams {
    #[must_use]
    pub const fn new(subaccount_id: u64) -> Self {
        Self {
            subaccount_id,
            instrument_name: None,
        }
    }

    #[must_use]
    pub fn with_instrument_name(mut self, instrument_name: impl Into<Ustr>) -> Self {
        self.instrument_name = Some(instrument_name.into());
        self
    }
}

/// Params for `private/cancel_by_label`.
///
/// For a subaccount-wide cancel, use [`Self::new`] or set `instrument_name` to `None`
/// in a struct literal. Use `..` in patterns that read only the subaccount and label.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct DeriveCancelByLabelParams {
    /// Owning subaccount identifier.
    pub subaccount_id: u64,
    /// User label to cancel.
    pub label: String,
    /// Instrument to cancel on. Omit for a subaccount-wide cancellation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instrument_name: Option<Ustr>,
}

impl DeriveCancelByLabelParams {
    #[must_use]
    pub fn new(subaccount_id: u64, label: impl Into<String>) -> Self {
        Self {
            subaccount_id,
            label: label.into(),
            instrument_name: None,
        }
    }

    /// Limits the cancellation to the given instrument.
    #[must_use]
    pub fn with_instrument_name(mut self, instrument_name: impl Into<Ustr>) -> Self {
        self.instrument_name = Some(instrument_name.into());
        self
    }
}

/// Params for `private/get_subaccount`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct DeriveGetSubaccountParams {
    /// Owning subaccount identifier.
    pub subaccount_id: u64,
}

impl DeriveGetSubaccountParams {
    #[must_use]
    pub const fn new(subaccount_id: u64) -> Self {
        Self { subaccount_id }
    }
}

/// Params for `private/get_open_orders`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct DeriveGetOpenOrdersParams {
    /// Owning subaccount identifier.
    pub subaccount_id: u64,
}

impl DeriveGetOpenOrdersParams {
    #[must_use]
    pub const fn new(subaccount_id: u64) -> Self {
        Self { subaccount_id }
    }
}

/// Params for `private/get_trigger_orders`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct DeriveGetTriggerOrdersParams {
    /// Owning subaccount identifier.
    pub subaccount_id: u64,
}

impl DeriveGetTriggerOrdersParams {
    #[must_use]
    pub const fn new(subaccount_id: u64) -> Self {
        Self { subaccount_id }
    }
}

/// Params for `private/get_order`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct DeriveGetOrderParams {
    /// Owning subaccount identifier.
    pub subaccount_id: u64,
    /// Venue order id.
    pub order_id: String,
}

impl DeriveGetOrderParams {
    #[must_use]
    pub fn new(subaccount_id: u64, order_id: impl Into<String>) -> Self {
        Self {
            subaccount_id,
            order_id: order_id.into(),
        }
    }
}

/// Params for `private/get_order_history`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct DeriveGetOrderHistoryParams {
    /// Owning subaccount identifier.
    pub subaccount_id: u64,
    /// Optional instrument scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instrument_name: Option<Ustr>,
    /// Optional inclusive lower timestamp bound in UNIX milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_timestamp: Option<i64>,
    /// Optional inclusive upper timestamp bound in UNIX milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_timestamp: Option<i64>,
    /// 1-indexed page number.
    pub page: u32,
    /// Page size.
    pub page_size: u32,
}

impl DeriveGetOrderHistoryParams {
    #[must_use]
    pub fn new(subaccount_id: u64, page: u32, page_size: u32) -> Self {
        Self {
            subaccount_id,
            instrument_name: None,
            from_timestamp: None,
            to_timestamp: None,
            page,
            page_size,
        }
    }

    #[must_use]
    pub fn with_instrument_name(mut self, instrument_name: impl Into<Ustr>) -> Self {
        self.instrument_name = Some(instrument_name.into());
        self
    }

    #[must_use]
    pub const fn with_window(
        mut self,
        from_timestamp: Option<i64>,
        to_timestamp: Option<i64>,
    ) -> Self {
        self.from_timestamp = from_timestamp;
        self.to_timestamp = to_timestamp;
        self
    }
}

/// Params for `private/get_trade_history`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct DeriveGetTradeHistoryParams {
    /// Owning subaccount identifier.
    pub subaccount_id: u64,
    /// Optional instrument scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instrument_name: Option<Ustr>,
    /// Optional inclusive lower timestamp bound in UNIX milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_timestamp: Option<i64>,
    /// Optional inclusive upper timestamp bound in UNIX milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_timestamp: Option<i64>,
    /// 1-indexed page number.
    pub page: u32,
    /// Page size.
    pub page_size: u32,
}

impl DeriveGetTradeHistoryParams {
    #[must_use]
    pub fn new(subaccount_id: u64, page: u32, page_size: u32) -> Self {
        Self {
            subaccount_id,
            instrument_name: None,
            from_timestamp: None,
            to_timestamp: None,
            page,
            page_size,
        }
    }

    #[must_use]
    pub fn with_instrument_name(mut self, instrument_name: impl Into<Ustr>) -> Self {
        self.instrument_name = Some(instrument_name.into());
        self
    }

    #[must_use]
    pub const fn with_window(
        mut self,
        from_timestamp: Option<i64>,
        to_timestamp: Option<i64>,
    ) -> Self {
        self.from_timestamp = from_timestamp;
        self.to_timestamp = to_timestamp;
        self
    }
}

/// Params for `private/get_positions`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct DeriveGetPositionsParams {
    /// Owning subaccount identifier.
    pub subaccount_id: u64,
}

impl DeriveGetPositionsParams {
    #[must_use]
    pub const fn new(subaccount_id: u64) -> Self {
        Self { subaccount_id }
    }
}

/// Builds typed params for a signed `private/order` request.
///
/// `wallet` is the owner address, `signer` the session-key signer,
/// and `nonce` / `signature_expiry_sec` come from
/// [`crate::signing::nonce::NonceManager`] and the configured expiry policy.
/// `explicit_price` overrides the limit price slot. Callers must supply it
/// for market orders because Derive signs the worst-acceptable price into the
/// EIP-712 trade module data.
///
/// # Errors
///
/// Returns an error if the order quantity is quote-denominated, the order type or flags are
/// unsupported, the instrument's `base_asset_address` cannot be parsed, decimal scaling fails,
/// a Market order has no `explicit_price`, or EIP-712 signing fails.
#[expect(clippy::too_many_arguments)]
pub fn order_to_derive_payload(
    order: &OrderAny,
    instrument: &DeriveInstrument,
    subaccount_id: u64,
    wallet: Address,
    signer: &PrivateKeySigner,
    nonce: u64,
    signature_expiry_sec: i64,
    module_address: Address,
    domain_separator: B256,
    action_typehash: B256,
    max_fee: Decimal,
    explicit_price: Option<Decimal>,
) -> anyhow::Result<DeriveOrderParams> {
    let (order_type, time_in_force) = validate_order_terms(order)?;
    let limit_price = resolve_limit_price(order, explicit_price)?;
    let amount = order.quantity().as_decimal();
    build_signed_order_params(
        order,
        instrument,
        &OrderSigningParams {
            subaccount_id,
            wallet,
            signer,
            nonce,
            signature_expiry_sec,
            module_address,
            domain_separator,
            action_typehash,
            max_fee,
        },
        &SignedOrderTerms {
            limit_price,
            amount,
            order_type,
            time_in_force,
            trigger_fields: None,
        },
    )
}

/// Builds typed params for a signed trigger `private/order` request.
///
/// Derive assigns the order id and stores the order off-book until triggered.
/// The legacy `conn_id` and `order_id` arguments are omitted from the wire.
///
/// # Errors
///
/// Returns an error if the order quantity is quote-denominated, the order type, flags, or trigger
/// source are unsupported, required prices are absent, the instrument's `base_asset_address` cannot
/// be parsed, decimal scaling fails, or EIP-712 signing fails.
#[expect(clippy::too_many_arguments)]
pub fn trigger_order_to_derive_payload(
    order: &OrderAny,
    instrument: &DeriveInstrument,
    subaccount_id: u64,
    wallet: Address,
    signer: &PrivateKeySigner,
    nonce: u64,
    signature_expiry_sec: i64,
    module_address: Address,
    domain_separator: B256,
    action_typehash: B256,
    max_fee: Decimal,
    explicit_price: Option<Decimal>,
    conn_id: impl Into<String>,
    order_id: impl Into<String>,
) -> anyhow::Result<DeriveTriggerOrderParams> {
    let (order_type, time_in_force, trigger_price_type) = validate_trigger_order_terms(order)?;
    let limit_price = resolve_limit_price(order, explicit_price)?;
    let amount = order.quantity().as_decimal();

    let trigger_price = order.trigger_price().ok_or_else(|| {
        anyhow::anyhow!(
            "missing trigger price for Derive trigger order {}",
            order.client_order_id()
        )
    })?;

    let trigger_fields = DeriveTriggerFields {
        trigger_price: trigger_price.as_decimal(),
        trigger_price_type,
        trigger_type: trigger_type_to_derive(order.order_type())?,
    };

    let order = build_signed_order_params(
        order,
        instrument,
        &OrderSigningParams {
            subaccount_id,
            wallet,
            signer,
            nonce,
            signature_expiry_sec,
            module_address,
            domain_separator,
            action_typehash,
            max_fee,
        },
        &SignedOrderTerms {
            limit_price,
            amount,
            order_type,
            time_in_force,
            trigger_fields: Some(trigger_fields),
        },
    )?;

    Ok(DeriveTriggerOrderParams {
        order,
        conn_id: conn_id.into(),
        order_id: order_id.into(),
    })
}

/// Builds typed params for a signed `private/replace` request.
///
/// Derive's replace endpoint atomically cancels a stale order and submits a
/// new signed order. The new-order half is signed against
/// [`TradeModuleData`] exactly like `private/order`.
///
/// # Errors
///
/// Returns an error if the order quantity is quote-denominated, even with `explicit_quantity`,
/// the order type or flags are unsupported, the instrument's `base_asset_address` cannot be parsed,
/// decimal scaling fails, a Market order has no `explicit_price`, or EIP-712 signing fails.
#[expect(clippy::too_many_arguments)]
pub fn order_replace_to_derive_payload(
    order: &OrderAny,
    instrument: &DeriveInstrument,
    subaccount_id: u64,
    wallet: Address,
    signer: &PrivateKeySigner,
    nonce: u64,
    signature_expiry_sec: i64,
    module_address: Address,
    domain_separator: B256,
    action_typehash: B256,
    max_fee: Decimal,
    explicit_quantity: Option<Decimal>,
    explicit_price: Option<Decimal>,
    order_id_to_cancel: &str,
) -> anyhow::Result<DeriveReplaceParams> {
    let (order_type, time_in_force) = validate_order_terms(order)?;
    let limit_price = resolve_limit_price(order, explicit_price)?;
    let amount = explicit_quantity.unwrap_or_else(|| order.quantity().as_decimal());

    let order = build_signed_order_params(
        order,
        instrument,
        &OrderSigningParams {
            subaccount_id,
            wallet,
            signer,
            nonce,
            signature_expiry_sec,
            module_address,
            domain_separator,
            action_typehash,
            max_fee,
        },
        &SignedOrderTerms {
            limit_price,
            amount,
            order_type,
            time_in_force,
            trigger_fields: None,
        },
    )?;

    Ok(DeriveReplaceParams {
        order,
        order_id_to_cancel: order_id_to_cancel.to_string(),
        expected_filled_amount: None,
    })
}

pub(crate) fn validate_order_support(order: &OrderAny) -> anyhow::Result<()> {
    validate_order_terms(order).map(|_| ())
}

pub(crate) fn validate_trigger_order_support(order: &OrderAny) -> anyhow::Result<()> {
    validate_trigger_order_terms(order).map(|_| ())
}

fn validate_order_terms(order: &OrderAny) -> anyhow::Result<(DeriveOrderType, DeriveTimeInForce)> {
    let order_type = order_type_to_derive(order.order_type()).map_err(|_| {
        OrderDeniedReason::UnsupportedOrderType {
            order_type: order.order_type(),
        }
    })?;

    let time_in_force = validate_order_flags(order, order_type)?;
    Ok((order_type, time_in_force))
}

fn validate_trigger_order_terms(
    order: &OrderAny,
) -> anyhow::Result<(DeriveOrderType, DeriveTimeInForce, DeriveTriggerPriceType)> {
    let order_type = trigger_order_type_to_derive(order.order_type()).map_err(|_| {
        OrderDeniedReason::UnsupportedOrderType {
            order_type: order.order_type(),
        }
    })?;

    let time_in_force = validate_order_flags(order, order_type)?;
    let trigger_type = order
        .trigger_type()
        .ok_or(OrderDeniedReason::MissingTriggerType)?;

    let trigger_price_type = trigger_price_type_to_derive(Some(trigger_type)).map_err(|e| {
        OrderDeniedReason::ValidationFailed {
            detail: e.to_string(),
        }
    })?;

    Ok((order_type, time_in_force, trigger_price_type))
}

fn validate_order_flags(
    order: &OrderAny,
    order_type: DeriveOrderType,
) -> anyhow::Result<DeriveTimeInForce> {
    if order.is_quote_quantity() {
        anyhow::bail!(OrderDeniedReason::unsupported_quote_quantity());
    }

    if order.display_qty().is_some() {
        anyhow::bail!(OrderDeniedReason::ValidationFailed {
            detail: "Derive does not support display_qty iceberg instructions".to_string(),
        });
    }

    let time_in_force = time_in_force_to_derive(order.time_in_force(), order.is_post_only())
        .map_err(|_| OrderDeniedReason::UnsupportedTimeInForce(order.time_in_force()))?;
    if order_type == DeriveOrderType::Market && order.is_post_only() {
        anyhow::bail!(OrderDeniedReason::unsupported_post_only());
    }

    if order.is_reduce_only()
        && order_type == DeriveOrderType::Limit
        && !matches!(
            time_in_force,
            DeriveTimeInForce::Ioc | DeriveTimeInForce::Fok
        )
    {
        anyhow::bail!(OrderDeniedReason::ValidationFailed {
            detail: "reduce-only Derive limit orders require IOC or FOK time-in-force".to_string(),
        });
    }

    Ok(time_in_force)
}

fn resolve_limit_price(
    order: &OrderAny,
    explicit_price: Option<Decimal>,
) -> anyhow::Result<Decimal> {
    match explicit_price {
        Some(p) => Ok(p),
        None => match order.price() {
            Some(p) => Ok(p.as_decimal()),
            None => anyhow::bail!(
                "missing limit price for order {} (market orders require an explicit slippage-adjusted price)",
                order.client_order_id(),
            ),
        },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DeriveTriggerFields {
    trigger_price: Decimal,
    trigger_price_type: DeriveTriggerPriceType,
    trigger_type: DeriveTriggerType,
}

struct OrderSigningParams<'a> {
    subaccount_id: u64,
    wallet: Address,
    signer: &'a PrivateKeySigner,
    nonce: u64,
    signature_expiry_sec: i64,
    module_address: Address,
    domain_separator: B256,
    action_typehash: B256,
    max_fee: Decimal,
}

struct SignedOrderTerms {
    limit_price: Decimal,
    amount: Decimal,
    order_type: DeriveOrderType,
    time_in_force: DeriveTimeInForce,
    trigger_fields: Option<DeriveTriggerFields>,
}

fn build_signed_order_params(
    order: &OrderAny,
    instrument: &DeriveInstrument,
    signing: &OrderSigningParams<'_>,
    terms: &SignedOrderTerms,
) -> anyhow::Result<DeriveOrderParams> {
    let direction = order_side_to_derive(order.order_side());

    let asset_address: Address = instrument.base_asset_address.parse().with_context(|| {
        format!(
            "failed to parse base_asset_address `{}`",
            instrument.base_asset_address.as_str(),
        )
    })?;

    let sub_id =
        U256::from_str_radix(instrument.base_asset_sub_id.as_str(), 10).with_context(|| {
            format!(
                "failed to parse base_asset_sub_id `{}`",
                instrument.base_asset_sub_id.as_str(),
            )
        })?;

    let trade = TradeModuleData {
        asset_address,
        sub_id,
        limit_price: terms.limit_price,
        amount: terms.amount,
        max_fee: signing.max_fee,
        recipient_id: signing.subaccount_id,
        is_bid: matches!(direction, DeriveOrderSide::Buy),
    };

    let ctx = ActionContext {
        subaccount_id: signing.subaccount_id,
        nonce: signing.nonce,
        module_address: signing.module_address,
        signature_expiry_sec: signing.signature_expiry_sec,
        owner: signing.wallet,
        signer: signing.signer.address(),
    };

    let mut action = SignedAction::new(
        ctx,
        &trade,
        signing.domain_separator,
        signing.action_typehash,
    );

    action
        .sign(signing.signer)
        .context("failed to sign Derive trade action")?;

    Ok(DeriveOrderParams {
        envelope: DeriveSignedEnvelope::from_signed_action(&action),
        instrument_name: instrument.instrument_name,
        direction,
        order_type: terms.order_type,
        time_in_force: terms.time_in_force,
        limit_price: terms.limit_price,
        amount: terms.amount,
        max_fee: signing.max_fee,
        label: order.client_order_id().to_string(),
        referral_code: DERIVE_NAUTILUS_REFERRAL_CODE.to_string(),
        reduce_only: order.is_reduce_only().then_some(true),
        mmp: order.is_post_only().then_some(false),
        trigger_price: terms.trigger_fields.as_ref().map(|f| f.trigger_price),
        trigger_price_type: terms.trigger_fields.as_ref().map(|f| f.trigger_price_type),
        trigger_type: terms.trigger_fields.as_ref().map(|f| f.trigger_type),
    })
}

const DERIVE_COLLECTION_MAX_PAGES: u32 = 1_000;
const DERIVE_COLLECTION_MAX_RESTARTS: u32 = 2;

pub(crate) struct PaginationCursor {
    page: u32,
    total: Option<(u32, i64)>,
    ids: HashSet<String>,
    snapshot_required: bool,
    restarts: u32,
}

impl PaginationCursor {
    pub(crate) fn new() -> Self {
        Self {
            page: 1,
            total: None,
            ids: HashSet::new(),
            snapshot_required: true,
            restarts: 0,
        }
    }

    pub(crate) fn new_public() -> Self {
        Self {
            snapshot_required: false,
            ..Self::new()
        }
    }

    pub(crate) const fn page(&self) -> u32 {
        self.page
    }

    pub(crate) fn is_complete(&self) -> bool {
        self.total
            .is_some_and(|(_, count)| usize::try_from(count) == Ok(self.ids.len()))
    }

    pub(crate) fn advance<'a>(
        &mut self,
        pagination: &DerivePaginationInfo,
        ids: impl Iterator<Item = &'a str>,
    ) -> HttpResult<bool> {
        let total = self.validated_total(pagination)?;
        let (pages, _) = total;
        if self.total_changed(total) {
            return Err(DeriveHttpError::Decode(
                "Derive page count changed during collection".to_string(),
            ));
        }

        let (horizon, _) = *self.total.get_or_insert(total);
        let mut progress = false;
        for id in ids {
            progress |= self.ids.insert(id.to_owned());
        }

        if !progress && (pages > 1 || pagination.count > 0) {
            if self.snapshot_required {
                return Err(DeriveHttpError::Decode(
                    "Derive pagination made no progress".to_string(),
                ));
            }

            return Ok(false);
        }

        if self.page >= horizon.min(pages) {
            return Ok(false);
        }

        self.page += 1;
        Ok(true)
    }

    pub(crate) fn restart_if_changed(
        &mut self,
        pagination: &DerivePaginationInfo,
    ) -> HttpResult<bool> {
        let total = self.validated_total(pagination)?;
        if !self.total_changed(total) || self.restarts >= DERIVE_COLLECTION_MAX_RESTARTS {
            return Ok(false);
        }

        let restarts = self.restarts + 1;

        *self = Self {
            restarts,
            ..Self::new()
        };

        Ok(true)
    }

    fn total_changed(&self, total: (u32, i64)) -> bool {
        self.snapshot_required && self.total.is_some_and(|previous| previous != total)
    }

    fn validated_total(&self, pagination: &DerivePaginationInfo) -> HttpResult<(u32, i64)> {
        let pages = u32::try_from(pagination.num_pages)
            .map_err(|_| DeriveHttpError::Decode("Invalid Derive page count".to_string()))?;

        if pagination.count < 0 || (pages == 0 && pagination.count != 0) {
            return Err(DeriveHttpError::Decode(
                "Invalid Derive record count".to_string(),
            ));
        }

        if (self.snapshot_required && pages > DERIVE_COLLECTION_MAX_PAGES)
            || (self.page >= DERIVE_COLLECTION_MAX_PAGES && self.page < pages)
        {
            return Err(DeriveHttpError::Decode(
                "Derive page count exceeds collection limit".to_string(),
            ));
        }

        Ok((pages, pagination.count))
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use nautilus_core::{UUID4, UnixNanos, string::secret::REDACTED};
    use nautilus_model::{
        enums::{OrderSide, OrderType, TimeInForce, TriggerType},
        identifiers::{ClientOrderId, InstrumentId, StrategyId, Symbol, TraderId},
        orders::{LimitOrder, MarketOrder, OrderTestBuilder},
        types::{Price, Quantity},
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;
    use serde_json::Value;

    use super::*;
    use crate::common::{consts::DERIVE_VENUE, enums::DeriveInstrumentType};

    #[rstest]
    #[case::empty(0, 0, None, false, 1)]
    #[case::single(1, 1, Some("native-only"), false, 1)]
    #[case::multiple(2, 2, Some("native-first"), true, 2)]
    fn test_pagination_initial_page_boundary(
        #[case] count: i64,
        #[case] num_pages: i64,
        #[case] id: Option<&str>,
        #[case] more: bool,
        #[case] next_page: u32,
    ) {
        let mut cursor = PaginationCursor::new();
        let result = cursor
            .advance(&DerivePaginationInfo { count, num_pages }, id.into_iter())
            .unwrap();
        assert_eq!(result, more);
        assert_eq!(cursor.page(), next_page);
    }

    #[rstest]
    fn test_public_pagination_accepts_long_history_with_bounded_progress() {
        let mut cursor = PaginationCursor::new_public();

        let result = cursor
            .advance(
                &DerivePaginationInfo {
                    count: 2_000,
                    num_pages: 2_000,
                },
                ["native-first"].into_iter(),
            )
            .unwrap();

        assert!(result);
        assert_eq!(cursor.page(), 2);
    }

    #[rstest]
    #[case::public(false)]
    #[case::private(true)]
    fn test_pagination_bounds_collection_work(#[case] snapshot_required: bool) {
        let mut cursor = if snapshot_required {
            PaginationCursor::new()
        } else {
            PaginationCursor::new_public()
        };

        cursor.page = DERIVE_COLLECTION_MAX_PAGES;

        let result = cursor.advance(
            &DerivePaginationInfo {
                count: 2_000,
                num_pages: 2_000,
            },
            ["native-next"].into_iter(),
        );

        assert_eq!(
            result.unwrap_err().to_string(),
            "decode error: Derive page count exceeds collection limit",
        );
        assert_eq!(cursor.page(), DERIVE_COLLECTION_MAX_PAGES);
    }

    fn canonical_wire<T: Serialize>(params: &T) -> String {
        let mut value = serde_json::to_value(params).unwrap();
        value.sort_all_objects();
        serde_json::to_string(&value).unwrap()
    }

    fn to_value<T: Serialize>(value: T) -> Value {
        serde_json::to_value(value).unwrap()
    }

    fn fixed_envelope(nonce: u64, signature: &str) -> DeriveSignedEnvelope {
        DeriveSignedEnvelope {
            subaccount_id: 30769,
            nonce,
            signer: "0xsigner".to_string(),
            signature_expiry_sec: 1_700_000_600 + (nonce as i64 - 123_456),
            signature: SecretString::from(signature),
        }
    }

    #[rstest]
    #[case(0)]
    #[case(1_695_836_058_725_001_000)]
    #[case(u64::MAX)]
    fn test_nonce_string_round_trip(#[case] nonce: u64) {
        let mut envelope = fixed_envelope(123_456, "0xabc");
        envelope.nonce = nonce;
        let wire = serde_json::to_value(&envelope).unwrap();
        let decoded: DeriveSignedEnvelope = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(wire["nonce"], nonce.to_string());
        assert_eq!(decoded, envelope);
    }

    #[rstest]
    #[case(Value::String(String::new()))]
    #[case(Value::String("-1".to_string()))]
    #[case(Value::String("18446744073709551616".to_string()))]
    #[case(Value::from(1_695_836_058_725_001_000_u64))]
    fn test_nonce_rejects_invalid_wire_values(#[case] nonce: Value) {
        let mut wire = serde_json::to_value(fixed_envelope(123_456, "0xabc")).unwrap();
        wire["nonce"] = nonce;
        assert!(serde_json::from_value::<DeriveSignedEnvelope>(wire).is_err());
    }

    #[rstest]
    #[case("limit_buy_round_mainnet", false)]
    #[case("limit_buy_round_mainnet", true)]
    #[cfg_attr(feature = "high-precision", case("precision_boundary_mainnet", false))]
    #[cfg_attr(feature = "high-precision", case("precision_boundary_mainnet", true))]
    #[case("limit_sell_fractional_testnet", false)]
    #[case("limit_sell_fractional_testnet", true)]
    fn test_order_and_replace_wire_match_v3_oracle(#[case] case: &str, #[case] replace: bool) {
        let oracle: Value = serde_json::from_str(include_str!(
            "../../test_data/common/signing_trade_action_vectors.json"
        ))
        .unwrap();
        let vector = oracle["vectors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["case"] == case)
            .unwrap();
        let trade = &vector["trade"];
        let price: Decimal = trade["limit_price"].as_str().unwrap().parse().unwrap();
        let amount: Decimal = trade["amount"].as_str().unwrap().parse().unwrap();
        let fee: Decimal = trade["max_fee"].as_str().unwrap().parse().unwrap();
        let side = if trade["is_bid"].as_bool().unwrap() {
            OrderSide::Buy
        } else {
            OrderSide::Sell
        };

        let order = build_test_limit_order(side, price, amount, false, false);
        let mut instrument = sample_perp_instrument();
        instrument.base_asset_address = trade["asset_address"].as_str().unwrap().into();
        instrument.base_asset_sub_id = trade["sub_id"].as_str().unwrap().into();
        let signer: PrivateKeySigner = vector["session_key"].as_str().unwrap().parse().unwrap();
        let wallet = vector["owner"].as_str().unwrap().parse().unwrap();
        let nonce = vector["nonce"].as_str().unwrap().parse().unwrap();
        let expiry = vector["signature_expiry_sec"].as_i64().unwrap();
        let module = vector["module_address"].as_str().unwrap().parse().unwrap();
        let domain = vector["domain_separator"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let typehash = vector["action_typehash"].as_str().unwrap().parse().unwrap();
        let subaccount = vector["subaccount_id"].as_u64().unwrap();

        let wire = if replace {
            serde_json::to_value(
                order_replace_to_derive_payload(
                    &order,
                    &instrument,
                    subaccount,
                    wallet,
                    &signer,
                    nonce,
                    expiry,
                    module,
                    domain,
                    typehash,
                    fee,
                    Some(amount),
                    Some(price),
                    "old-order",
                )
                .unwrap(),
            )
            .unwrap()
        } else {
            serde_json::to_value(
                order_to_derive_payload(
                    &order,
                    &instrument,
                    subaccount,
                    wallet,
                    &signer,
                    nonce,
                    expiry,
                    module,
                    domain,
                    typehash,
                    fee,
                    None,
                )
                .unwrap(),
            )
            .unwrap()
        };

        let transmitted = TradeModuleData {
            asset_address: instrument.base_asset_address.as_str().parse().unwrap(),
            sub_id: U256::from_str_radix(instrument.base_asset_sub_id.as_str(), 10).unwrap(),
            limit_price: wire["limit_price"].as_str().unwrap().parse().unwrap(),
            amount: wire["amount"].as_str().unwrap().parse().unwrap(),
            max_fee: wire["max_fee"].as_str().unwrap().parse().unwrap(),
            recipient_id: wire["subaccount_id"].as_u64().unwrap(),
            is_bid: wire["direction"] == "buy",
        };

        assert_ne!(wallet, signer.address());
        assert_eq!(
            format!(
                "0x{}",
                alloy_primitives::hex::encode(transmitted.encode().unwrap())
            ),
            vector["module_data"]
        );
        assert_eq!(wire["nonce"], vector["nonce"]);
        assert_eq!(
            wire["signer"].as_str().unwrap().to_ascii_lowercase(),
            vector["signer"].as_str().unwrap().to_ascii_lowercase()
        );
        assert_eq!(wire["signature_expiry_sec"], vector["signature_expiry_sec"]);
        assert_eq!(wire["signature"], vector["signature"]);
    }

    #[rstest]
    #[case("limit_price", false)]
    #[case("amount", false)]
    #[case("max_fee", false)]
    #[case("limit_price", true)]
    #[case("amount", true)]
    #[case("max_fee", true)]
    fn test_order_and_replace_reject_excess_precision(#[case] field: &str, #[case] replace: bool) {
        let order = build_test_limit_order(OrderSide::Buy, dec!(3500), dec!(1), false, false);
        let instrument = sample_perp_instrument();
        let signer = sample_signer();

        let price = if field == "limit_price" {
            dec!(3500.0000000000001)
        } else {
            dec!(3500)
        };

        let amount = if field == "amount" {
            dec!(1.0000000000001)
        } else {
            dec!(1)
        };

        let fee = if field == "max_fee" {
            dec!(0.5000000000001)
        } else {
            dec!(0.5)
        };

        let error = if replace {
            order_replace_to_derive_payload(
                &order,
                &instrument,
                30769,
                sample_wallet(),
                &signer,
                1_700_000_000_000_000_000,
                fresh_expiry_secs(),
                sample_module(),
                sample_domain(),
                sample_typehash(),
                fee,
                Some(amount),
                Some(price),
                "old-order",
            )
            .unwrap_err()
        } else {
            build_signed_order_params(
                &order,
                &instrument,
                &OrderSigningParams {
                    subaccount_id: 30769,
                    wallet: sample_wallet(),
                    signer: &signer,
                    nonce: 1_700_000_000_000_000_000,
                    signature_expiry_sec: fresh_expiry_secs(),
                    module_address: sample_module(),
                    domain_separator: sample_domain(),
                    action_typehash: sample_typehash(),
                    max_fee: fee,
                },
                &SignedOrderTerms {
                    limit_price: price,
                    amount,
                    order_type: DeriveOrderType::Limit,
                    time_in_force: DeriveTimeInForce::Gtc,
                    trigger_fields: None,
                },
            )
            .unwrap_err()
        };

        let message = format!("{error:#}");
        assert!(message.contains(field), "{message}");
        assert!(
            message.contains("financial input exceeds 12 fractional digits"),
            "{message}"
        );
    }

    #[rstest]
    fn test_order_params_wire_round_trip_omits_unset_optionals() {
        let params = DeriveOrderParams {
            envelope: fixed_envelope(123_456, "0xabc"),
            instrument_name: "ETH-PERP".into(),
            direction: DeriveOrderSide::Buy,
            order_type: DeriveOrderType::Limit,
            time_in_force: DeriveTimeInForce::Gtc,
            limit_price: dec!(3500.01),
            amount: dec!(1.25),
            max_fee: dec!(0.5),
            label: "client-1".to_string(),
            referral_code: DERIVE_NAUTILUS_REFERRAL_CODE.to_string(),
            reduce_only: None,
            mmp: None,
            trigger_price: None,
            trigger_price_type: None,
            trigger_type: None,
        };

        let debug = format!("{params:?}");

        let wire = canonical_wire(&params);
        let expected = include_str!("../../test_data/common/private_order_params_limit.json")
            .trim_end_matches('\n');
        let round_trip: DeriveOrderParams = serde_json::from_str(&wire).unwrap();

        assert_eq!(wire, expected);
        assert_eq!(round_trip, params);
        assert!(debug.contains(REDACTED));
        assert!(!debug.contains("0xabc"));
    }

    #[rstest]
    fn test_replace_params_wire_round_trip_includes_set_optionals() {
        let params = DeriveReplaceParams {
            order: DeriveOrderParams {
                envelope: fixed_envelope(123_457, "0xdef"),
                instrument_name: "ETH-PERP".into(),
                direction: DeriveOrderSide::Sell,
                order_type: DeriveOrderType::Limit,
                time_in_force: DeriveTimeInForce::PostOnly,
                limit_price: dec!(3499.5),
                amount: dec!(2),
                max_fee: dec!(0),
                label: "client-2".to_string(),
                referral_code: DERIVE_NAUTILUS_REFERRAL_CODE.to_string(),
                reduce_only: Some(true),
                mmp: Some(false),
                trigger_price: None,
                trigger_price_type: None,
                trigger_type: None,
            },
            order_id_to_cancel: "ord-stale-1".to_string(),
            expected_filled_amount: None,
        };

        let wire = canonical_wire(&params);
        let expected =
            include_str!("../../test_data/common/private_replace_params_reduce_mmp.json")
                .trim_end_matches('\n');
        let round_trip: DeriveReplaceParams = serde_json::from_str(&wire).unwrap();

        assert_eq!(wire, expected);
        assert_eq!(round_trip, params);
    }

    #[rstest]
    fn test_history_params_wire_round_trip_omits_unset_filters() {
        let params = DeriveGetOrderHistoryParams::new(30769, 2, 500);

        let wire = canonical_wire(&params);
        let expected =
            include_str!("../../test_data/common/private_order_history_params_required.json")
                .trim_end_matches('\n');
        let round_trip: DeriveGetOrderHistoryParams = serde_json::from_str(&wire).unwrap();

        assert_eq!(wire, expected);
        assert_eq!(round_trip, params);
    }

    #[rstest]
    fn test_trigger_order_params_wire_round_trip_includes_trigger_fields() {
        let params = DeriveTriggerOrderParams {
            order: DeriveOrderParams {
                envelope: fixed_envelope(123_458, "0xfeed"),
                instrument_name: "ETH-PERP".into(),
                direction: DeriveOrderSide::Sell,
                order_type: DeriveOrderType::Market,
                time_in_force: DeriveTimeInForce::Gtc,
                limit_price: dec!(3400),
                amount: dec!(0.1),
                max_fee: dec!(0.5),
                label: "client-stop-1".to_string(),
                referral_code: DERIVE_NAUTILUS_REFERRAL_CODE.to_string(),
                reduce_only: Some(true),
                mmp: None,
                trigger_price: Some(dec!(3450)),
                trigger_price_type: Some(DeriveTriggerPriceType::Mark),
                trigger_type: Some(DeriveTriggerType::Stoploss),
            },
            conn_id: "conn-1".to_string(),
            order_id: "trigger-order-1".to_string(),
        };

        let wire = canonical_wire(&params);
        let expected =
            include_str!("../../test_data/common/private_trigger_order_params_stop_market.json")
                .trim_end_matches('\n');
        let round_trip: DeriveTriggerOrderParams = serde_json::from_str(&wire).unwrap();

        assert_eq!(wire, expected);
        assert_eq!(round_trip.order, params.order);
        assert_eq!(round_trip.conn_id, "");
        assert_eq!(round_trip.order_id, "");
    }

    fn sample_perp_instrument() -> DeriveInstrument {
        // Manually-constructed instrument record that satisfies signing's
        // address/sub-id parsing without depending on an on-disk fixture.
        DeriveInstrument {
            amount_step: dec!(0.001),
            base_asset_address: "0x000000000000000000000000000000000000abcd".into(),
            base_asset_sub_id: "42".into(),
            base_currency: "ETH".into(),
            base_fee: dec!(0),
            instrument_name: "ETH-PERP".into(),
            instrument_type: DeriveInstrumentType::Perp,
            is_active: true,
            maker_fee_rate: dec!(0.0001),
            mark_price_fee_rate_cap: None,
            maximum_amount: dec!(1000),
            minimum_amount: dec!(0.001),
            option_details: None,
            perp_details: None,
            quote_currency: "USDC".into(),
            scheduled_activation: 0,
            scheduled_deactivation: 0,
            taker_fee_rate: dec!(0.0005),
            tick_size: dec!(0.01),
            raw: None,
        }
    }

    fn sample_signer() -> PrivateKeySigner {
        "0x2ae8be44db8a590d20bffbe3b6872df9b569147d3bf6801a35a28281a4816bbd"
            .parse()
            .unwrap()
    }

    fn sample_wallet() -> Address {
        "0x000000000000000000000000000000000000aaaa"
            .parse()
            .unwrap()
    }

    fn sample_module() -> Address {
        "0x000000000000000000000000000000000000bbbb"
            .parse()
            .unwrap()
    }

    fn sample_domain() -> B256 {
        "0x2222222222222222222222222222222222222222222222222222222222222222"
            .parse()
            .unwrap()
    }

    fn sample_typehash() -> B256 {
        "0x1111111111111111111111111111111111111111111111111111111111111111"
            .parse()
            .unwrap()
    }

    fn fresh_expiry_secs() -> i64 {
        (SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64)
            + 3600
    }

    fn build_test_limit_order(
        side: OrderSide,
        price: Decimal,
        qty: Decimal,
        post_only: bool,
        reduce_only: bool,
    ) -> OrderAny {
        build_test_limit_order_with_time_in_force(
            side,
            price,
            qty,
            TimeInForce::Gtc,
            post_only,
            reduce_only,
        )
    }

    fn build_test_limit_order_with_time_in_force(
        side: OrderSide,
        price: Decimal,
        qty: Decimal,
        time_in_force: TimeInForce,
        post_only: bool,
        reduce_only: bool,
    ) -> OrderAny {
        OrderAny::Limit(LimitOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("S-1"),
            InstrumentId::new(Symbol::new("ETH-PERP"), *DERIVE_VENUE),
            ClientOrderId::from("STRAT-PAYLOAD-1"),
            side,
            Quantity::from_decimal(qty).unwrap(),
            Price::from_decimal(price).unwrap(),
            time_in_force,
            None,
            post_only,
            reduce_only,
            false,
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

    fn build_test_stop_market_order() -> OrderAny {
        build_test_trigger_order(
            OrderType::StopMarket,
            OrderSide::Buy,
            None,
            TriggerType::Default,
        )
    }

    fn build_test_trigger_order(
        order_type: OrderType,
        side: OrderSide,
        price: Option<Decimal>,
        trigger_type: TriggerType,
    ) -> OrderAny {
        let mut builder = OrderTestBuilder::new(order_type);
        builder
            .instrument_id(InstrumentId::new(Symbol::new("ETH-PERP"), *DERIVE_VENUE))
            .client_order_id(ClientOrderId::from("STRAT-PAYLOAD-STOP"))
            .side(side)
            .quantity(Quantity::from_decimal(dec!(1)).unwrap())
            .trigger_price(Price::from_decimal(dec!(3600)).unwrap())
            .trigger_type(trigger_type)
            .time_in_force(TimeInForce::Gtc);

        if let Some(price) = price {
            builder.price(Price::from_decimal(price).unwrap());
        }

        builder.build()
    }

    fn build_test_market_order(side: OrderSide, qty: Decimal) -> OrderAny {
        OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("S-1"),
            InstrumentId::new(Symbol::new("ETH-PERP"), *DERIVE_VENUE),
            ClientOrderId::from("STRAT-PAYLOAD-MK"),
            side,
            Quantity::from_decimal(qty).unwrap(),
            TimeInForce::Ioc,
            UUID4::new(),
            UnixNanos::default(),
            false,
            false,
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
    #[case(OrderType::Limit)]
    #[case(OrderType::Market)]
    #[case(OrderType::StopMarket)]
    #[case(OrderType::StopLimit)]
    #[case(OrderType::MarketIfTouched)]
    #[case(OrderType::LimitIfTouched)]
    fn test_payload_quote_qty_rejection_and_exact_base_amount(
        #[case] order_type: OrderType,
        #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
        #[values(false, true)] quote_qty: bool,
    ) {
        let mut order = OrderTestBuilder::new(order_type)
            .instrument_id(InstrumentId::from("ETH-PERP.DERIVE"))
            .side(side)
            .quantity(Quantity::from("1.237"))
            .price(Price::from("3500.00"))
            .trigger_price(Price::from("3500.00"))
            .trigger_type(TriggerType::MarkPrice)
            .time_in_force(TimeInForce::Ioc)
            .build();
        order.set_is_quote_quantity(quote_qty);
        let instrument = sample_perp_instrument();
        let signer = sample_signer();

        let result = if matches!(order_type, OrderType::Limit | OrderType::Market) {
            order_to_derive_payload(
                &order,
                &instrument,
                30769,
                sample_wallet(),
                &signer,
                17_000_000_000_001,
                fresh_expiry_secs(),
                sample_module(),
                sample_domain(),
                sample_typehash(),
                dec!(1),
                Some(dec!(3500)),
            )
        } else {
            trigger_order_to_derive_payload(
                &order,
                &instrument,
                30769,
                sample_wallet(),
                &signer,
                17_000_000_000_001,
                fresh_expiry_secs(),
                sample_module(),
                sample_domain(),
                sample_typehash(),
                dec!(1),
                Some(dec!(3500)),
                "conn-1",
                "trigger-1",
            )
            .map(|payload| payload.order)
        };

        if quote_qty {
            let error = result.unwrap_err();
            assert_eq!(error.to_string(), "UNSUPPORTED_QUOTE_QUANTITY");
            assert_eq!(
                error.downcast_ref::<OrderDeniedReason>(),
                Some(&OrderDeniedReason::unsupported_quote_quantity())
            );
        } else {
            assert_eq!(result.unwrap().amount, dec!(1.237));
        }

        if matches!(order_type, OrderType::Limit | OrderType::Market) {
            for explicit_qty in [None, Some(dec!(0.419))] {
                let result = order_replace_to_derive_payload(
                    &order,
                    &instrument,
                    30769,
                    sample_wallet(),
                    &signer,
                    17_000_000_000_002,
                    fresh_expiry_secs(),
                    sample_module(),
                    sample_domain(),
                    sample_typehash(),
                    dec!(1),
                    explicit_qty,
                    Some(dec!(3500)),
                    "old-order",
                );

                if quote_qty {
                    assert_eq!(
                        result.unwrap_err().to_string(),
                        "UNSUPPORTED_QUOTE_QUANTITY"
                    );
                } else {
                    assert_eq!(
                        result.unwrap().order.amount,
                        explicit_qty.unwrap_or(dec!(1.237))
                    );
                }
            }
        }
    }

    #[rstest]
    fn test_order_to_derive_payload_limit_carries_all_required_fields() {
        let order = build_test_limit_order(OrderSide::Buy, dec!(3500), dec!(1), false, false);
        let instrument = sample_perp_instrument();
        let signer = sample_signer();
        let payload = order_to_derive_payload(
            &order,
            &instrument,
            30769,
            sample_wallet(),
            &signer,
            17_000_000_000_001,
            fresh_expiry_secs(),
            sample_module(),
            sample_domain(),
            sample_typehash(),
            dec!(1),
            None,
        )
        .map(to_value)
        .expect("payload built");

        assert_eq!(payload["instrument_name"], "ETH-PERP");
        assert_eq!(payload["direction"], "buy");
        assert_eq!(payload["order_type"], "limit");
        assert_eq!(payload["time_in_force"], "gtc");
        assert_eq!(payload["label"], "STRAT-PAYLOAD-1");
        assert_eq!(payload["referral_code"], "nautilus");
        assert_eq!(payload["limit_price"], "3500");
        assert_eq!(payload["amount"], "1");
        assert_eq!(payload["max_fee"], "1");
        assert_eq!(payload["subaccount_id"], 30769);
        assert_eq!(payload["nonce"], "17000000000001");
        assert!(payload["signature_expiry_sec"].as_i64().unwrap() > 0);
        let signature = payload["signature"].as_str().unwrap();
        assert!(signature.starts_with("0x"));
        assert_eq!(signature.len(), 2 + 130, "65-byte sig = 132 hex chars");
        assert!(payload.get("reduce_only").is_none());
        assert!(payload.get("mmp").is_none());
    }

    #[rstest]
    fn test_order_to_derive_payload_accepts_uint256_sub_id() {
        let order = build_test_limit_order(OrderSide::Buy, dec!(1), dec!(0.1), true, false);
        let mut instrument = sample_perp_instrument();
        instrument.instrument_name = "ETH-20260529-2200-C".into();
        instrument.base_asset_sub_id = "39614082202024973918552016768".into();
        instrument.instrument_type = DeriveInstrumentType::Option;
        let signer = sample_signer();
        let payload = order_to_derive_payload(
            &order,
            &instrument,
            30769,
            sample_wallet(),
            &signer,
            17_000_000_000_002,
            fresh_expiry_secs(),
            sample_module(),
            sample_domain(),
            sample_typehash(),
            dec!(1),
            None,
        )
        .map(to_value)
        .expect("payload built");

        assert_eq!(payload["instrument_name"], "ETH-20260529-2200-C");
        assert_eq!(payload["time_in_force"], "post_only");
        assert!(payload["signature"].as_str().unwrap().starts_with("0x"));
    }

    #[rstest]
    #[case(TimeInForce::Gtc, false, "gtc")]
    #[case(TimeInForce::Ioc, false, "ioc")]
    #[case(TimeInForce::Fok, false, "fok")]
    #[case(TimeInForce::Gtc, true, "post_only")]
    fn test_order_to_derive_payload_carries_supported_time_in_force(
        #[case] time_in_force: TimeInForce,
        #[case] post_only: bool,
        #[case] expected: &str,
    ) {
        let order = build_test_limit_order_with_time_in_force(
            OrderSide::Buy,
            dec!(3500),
            dec!(1),
            time_in_force,
            post_only,
            false,
        );
        let instrument = sample_perp_instrument();
        let signer = sample_signer();
        let payload = order_to_derive_payload(
            &order,
            &instrument,
            30769,
            sample_wallet(),
            &signer,
            17_000_000_000_002,
            fresh_expiry_secs(),
            sample_module(),
            sample_domain(),
            sample_typehash(),
            dec!(0),
            None,
        )
        .map(to_value)
        .expect("payload built");

        assert_eq!(payload["time_in_force"], expected);
    }

    #[rstest]
    #[case(TimeInForce::Ioc, false, true, "ioc", Some(true), None)]
    #[case(TimeInForce::Gtc, true, false, "post_only", None, Some(false))]
    fn test_order_to_derive_payload_emits_supported_reduce_only_and_mmp_flags(
        #[case] time_in_force: TimeInForce,
        #[case] post_only: bool,
        #[case] reduce_only: bool,
        #[case] expected_tif: &str,
        #[case] expected_reduce_only: Option<bool>,
        #[case] expected_mmp: Option<bool>,
    ) {
        let order = build_test_limit_order_with_time_in_force(
            OrderSide::Sell,
            dec!(3500),
            dec!(1),
            time_in_force,
            post_only,
            reduce_only,
        );
        let instrument = sample_perp_instrument();
        let signer = sample_signer();
        let payload = order_to_derive_payload(
            &order,
            &instrument,
            30769,
            sample_wallet(),
            &signer,
            17_000_000_000_002,
            fresh_expiry_secs(),
            sample_module(),
            sample_domain(),
            sample_typehash(),
            dec!(0),
            None,
        )
        .map(to_value)
        .expect("payload built");

        assert_eq!(payload["direction"], "sell");
        assert_eq!(payload["time_in_force"], expected_tif);
        assert_eq!(
            payload["reduce_only"],
            serde_json::to_value(expected_reduce_only).unwrap()
        );
        assert_eq!(payload["mmp"], serde_json::to_value(expected_mmp).unwrap());
    }

    #[rstest]
    #[case::limit(OrderType::Limit, false)]
    #[case::stop_market(OrderType::StopMarket, false)]
    #[case::stop_limit(OrderType::StopLimit, false)]
    #[case::limit_if_touched(OrderType::LimitIfTouched, false)]
    #[case::replace(OrderType::Limit, true)]
    fn test_payload_display_qty_rejection_and_ordinary_orders(
        #[case] order_type: OrderType,
        #[case] replace: bool,
        #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
        #[values(None, Some("0.137"), Some("0.000"), Some("1.237"))] display_qty: Option<&str>,
    ) {
        let mut builder = OrderTestBuilder::new(order_type);
        builder
            .instrument_id(InstrumentId::from("ETH-PERP.DERIVE"))
            .side(side)
            .quantity(Quantity::from("1.237"))
            .price(Price::from("3500.00"))
            .trigger_price(Price::from("3500.00"))
            .trigger_type(TriggerType::MarkPrice)
            .time_in_force(TimeInForce::Gtc);

        if let Some(qty) = display_qty {
            builder.display_qty(Quantity::from(qty));
        }

        let order = builder.build();
        let mut instrument = sample_perp_instrument();
        if display_qty.is_some() {
            instrument.base_asset_address = "invalid-address".into();
        }

        let explicit_price = (order_type == OrderType::StopMarket).then_some(dec!(3500));
        let signer = sample_signer();

        let result = if replace {
            order_replace_to_derive_payload(
                &order,
                &instrument,
                30769,
                sample_wallet(),
                &signer,
                17_000_000_000_001,
                fresh_expiry_secs(),
                sample_module(),
                sample_domain(),
                sample_typehash(),
                dec!(1),
                Some(dec!(0.419)),
                Some(dec!(3500)),
                "old-order",
            )
            .map(|payload| payload.order)
        } else if order_type == OrderType::Limit {
            order_to_derive_payload(
                &order,
                &instrument,
                30769,
                sample_wallet(),
                &signer,
                17_000_000_000_001,
                fresh_expiry_secs(),
                sample_module(),
                sample_domain(),
                sample_typehash(),
                dec!(1),
                None,
            )
        } else {
            trigger_order_to_derive_payload(
                &order,
                &instrument,
                30769,
                sample_wallet(),
                &signer,
                17_000_000_000_001,
                fresh_expiry_secs(),
                sample_module(),
                sample_domain(),
                sample_typehash(),
                dec!(1),
                explicit_price,
                "conn-1",
                "trigger-1",
            )
            .map(|payload| payload.order)
        };

        assert_eq!(order.display_qty(), display_qty.map(Quantity::from));

        if display_qty.is_some() {
            assert_eq!(
                result.unwrap_err().to_string(),
                "VALIDATION_FAILED: Derive does not support display_qty iceberg instructions"
            );
        } else {
            let payload = result.unwrap();
            assert_eq!(
                payload.amount,
                if replace { dec!(0.419) } else { dec!(1.237) }
            );
            assert_eq!(payload.limit_price, dec!(3500));
        }
    }

    #[rstest]
    fn test_order_to_derive_payload_market_uses_explicit_price_override() {
        let order = build_test_market_order(OrderSide::Buy, dec!(0.5));
        let instrument = sample_perp_instrument();
        let signer = sample_signer();
        let payload = order_to_derive_payload(
            &order,
            &instrument,
            30769,
            sample_wallet(),
            &signer,
            17_000_000_000_003,
            fresh_expiry_secs(),
            sample_module(),
            sample_domain(),
            sample_typehash(),
            dec!(0),
            Some(dec!(3519)),
        )
        .map(to_value)
        .expect("payload built");

        assert_eq!(payload["order_type"], "market");
        assert_eq!(payload["limit_price"], "3519");
    }

    #[rstest]
    fn test_order_to_derive_payload_market_without_explicit_price_errors() {
        let order = build_test_market_order(OrderSide::Buy, dec!(0.5));
        let instrument = sample_perp_instrument();
        let signer = sample_signer();
        let err = order_to_derive_payload(
            &order,
            &instrument,
            30769,
            sample_wallet(),
            &signer,
            17_000_000_000_004,
            fresh_expiry_secs(),
            sample_module(),
            sample_domain(),
            sample_typehash(),
            dec!(0),
            None,
        )
        .expect_err("market without price must error");

        assert!(
            err.to_string().contains("missing limit price"),
            "unexpected error: {err}",
        );
    }

    #[rstest]
    #[case(TimeInForce::Day, false, "UNSUPPORTED_TIME_IN_FORCE")]
    #[case(TimeInForce::Day, true, "UNSUPPORTED_TIME_IN_FORCE")]
    #[case(TimeInForce::Ioc, true, "UNSUPPORTED_TIME_IN_FORCE")]
    #[case(TimeInForce::Fok, true, "UNSUPPORTED_TIME_IN_FORCE")]
    fn test_order_to_derive_payload_rejects_unsupported_tif(
        #[case] time_in_force: TimeInForce,
        #[case] post_only: bool,
        #[case] reason_fragment: &str,
    ) {
        let order = build_test_limit_order_with_time_in_force(
            OrderSide::Buy,
            dec!(3500),
            dec!(1),
            time_in_force,
            post_only,
            false,
        );
        let instrument = sample_perp_instrument();
        let signer = sample_signer();
        let err = order_to_derive_payload(
            &order,
            &instrument,
            30769,
            sample_wallet(),
            &signer,
            17_000_000_000_005,
            fresh_expiry_secs(),
            sample_module(),
            sample_domain(),
            sample_typehash(),
            dec!(0),
            None,
        )
        .expect_err("unsupported TIF must error");

        assert!(
            err.to_string().contains(reason_fragment),
            "unexpected error: {err}",
        );
    }

    #[rstest]
    fn test_order_to_derive_payload_rejects_stop_order_before_price_resolution() {
        let order = build_test_stop_market_order();
        let instrument = sample_perp_instrument();
        let signer = sample_signer();
        let err = order_to_derive_payload(
            &order,
            &instrument,
            30769,
            sample_wallet(),
            &signer,
            17_000_000_000_006,
            fresh_expiry_secs(),
            sample_module(),
            sample_domain(),
            sample_typehash(),
            dec!(0),
            None,
        )
        .expect_err("unsupported order type must error");

        assert!(
            err.to_string().contains("UNSUPPORTED_ORDER_TYPE"),
            "unexpected error: {err}",
        );
        assert!(
            !err.to_string().contains("missing limit price"),
            "unexpected error: {err}",
        );
    }

    #[rstest]
    fn test_trigger_order_to_derive_payload_stop_market_uses_mark_trigger() {
        let order = build_test_trigger_order(
            OrderType::StopMarket,
            OrderSide::Sell,
            None,
            TriggerType::MarkPrice,
        );
        let instrument = sample_perp_instrument();
        let signer = sample_signer();
        let payload = trigger_order_to_derive_payload(
            &order,
            &instrument,
            30769,
            sample_wallet(),
            &signer,
            17_000_000_000_007,
            fresh_expiry_secs(),
            sample_module(),
            sample_domain(),
            sample_typehash(),
            dec!(1),
            Some(dec!(3400)),
            "conn-1",
            "trigger-1",
        )
        .map(to_value)
        .expect("trigger payload built");

        assert_eq!(payload.get("conn_id"), None);
        assert_eq!(payload.get("order_id"), None);
        assert_eq!(payload["direction"], "sell");
        assert_eq!(payload["order_type"], "market");
        assert_eq!(payload["limit_price"], "3400");
        assert_eq!(payload["trigger_price"], "3600");
        assert_eq!(payload["trigger_price_type"], "mark");
        assert_eq!(payload["trigger_type"], "stoploss");
    }

    #[rstest]
    fn test_trigger_order_to_derive_payload_stop_limit_maps_limit_stoploss() {
        let order = build_test_trigger_order(
            OrderType::StopLimit,
            OrderSide::Sell,
            Some(dec!(3500)),
            TriggerType::MarkPrice,
        );
        let instrument = sample_perp_instrument();
        let signer = sample_signer();
        let payload = trigger_order_to_derive_payload(
            &order,
            &instrument,
            30769,
            sample_wallet(),
            &signer,
            17_000_000_000_008,
            fresh_expiry_secs(),
            sample_module(),
            sample_domain(),
            sample_typehash(),
            dec!(1),
            None,
            "conn-1",
            "trigger-2",
        )
        .map(to_value)
        .expect("trigger payload built");

        assert_eq!(payload["order_type"], "limit");
        assert_eq!(payload["limit_price"], "3500");
        assert_eq!(payload["trigger_type"], "stoploss");
    }

    #[rstest]
    #[case(
        OrderType::MarketIfTouched,
        DeriveOrderType::Market,
        DeriveTriggerType::Takeprofit
    )]
    #[case(
        OrderType::LimitIfTouched,
        DeriveOrderType::Limit,
        DeriveTriggerType::Takeprofit
    )]
    fn test_trigger_order_to_derive_payload_take_profit_types(
        #[case] order_type: OrderType,
        #[case] expected_order_type: DeriveOrderType,
        #[case] expected_trigger_type: DeriveTriggerType,
    ) {
        let price = if order_type == OrderType::LimitIfTouched {
            Some(dec!(3700))
        } else {
            None
        };

        let explicit_price = if price.is_none() {
            Some(dec!(3705))
        } else {
            None
        };

        let order =
            build_test_trigger_order(order_type, OrderSide::Buy, price, TriggerType::MarkPrice);
        let instrument = sample_perp_instrument();
        let signer = sample_signer();
        let payload = trigger_order_to_derive_payload(
            &order,
            &instrument,
            30769,
            sample_wallet(),
            &signer,
            17_000_000_000_009,
            fresh_expiry_secs(),
            sample_module(),
            sample_domain(),
            sample_typehash(),
            dec!(1),
            explicit_price,
            "conn-1",
            "trigger-3",
        )
        .expect("trigger payload built");

        assert_eq!(payload.order.order_type, expected_order_type);
        assert_eq!(payload.order.trigger_type, Some(expected_trigger_type));
    }

    #[rstest]
    fn test_trigger_order_to_derive_payload_rejects_index_trigger_price_type() {
        let order = build_test_trigger_order(
            OrderType::StopMarket,
            OrderSide::Buy,
            None,
            TriggerType::IndexPrice,
        );
        let instrument = sample_perp_instrument();
        let signer = sample_signer();
        let err = trigger_order_to_derive_payload(
            &order,
            &instrument,
            30769,
            sample_wallet(),
            &signer,
            17_000_000_000_010,
            fresh_expiry_secs(),
            sample_module(),
            sample_domain(),
            sample_typehash(),
            dec!(1),
            Some(dec!(3618)),
            "conn-1",
            "trigger-4",
        )
        .expect_err("index trigger price type must fail");

        assert!(
            err.to_string()
                .contains("Derive currently accepts only MarkPrice"),
            "unexpected error: {err}",
        );
    }

    #[rstest]
    fn test_trigger_order_to_derive_payload_maps_default_trigger_type_to_mark() {
        let order = build_test_trigger_order(
            OrderType::StopMarket,
            OrderSide::Buy,
            None,
            TriggerType::Default,
        );
        let instrument = sample_perp_instrument();
        let signer = sample_signer();
        let payload = trigger_order_to_derive_payload(
            &order,
            &instrument,
            30769,
            sample_wallet(),
            &signer,
            17_000_000_000_011,
            fresh_expiry_secs(),
            sample_module(),
            sample_domain(),
            sample_typehash(),
            dec!(1),
            Some(dec!(3618)),
            "conn-1",
            "trigger-5",
        )
        .expect("default trigger type should map to mark");

        assert_eq!(
            payload.order.trigger_price_type,
            Some(DeriveTriggerPriceType::Mark),
        );
    }

    #[rstest]
    fn test_order_replace_to_derive_payload_stamps_cancel_clause_and_overrides() {
        let order = build_test_limit_order(OrderSide::Buy, dec!(3500), dec!(1), false, false);
        let instrument = sample_perp_instrument();
        let signer = sample_signer();
        let payload = order_replace_to_derive_payload(
            &order,
            &instrument,
            30769,
            sample_wallet(),
            &signer,
            17_000_000_000_010,
            fresh_expiry_secs(),
            sample_module(),
            sample_domain(),
            sample_typehash(),
            dec!(1),
            Some(dec!(2)),
            Some(dec!(3505)),
            "ord-stale-1",
        )
        .map(to_value)
        .expect("replace payload built");

        assert_eq!(payload["order_id_to_cancel"], "ord-stale-1");
        assert_eq!(payload["amount"], "2");
        assert_eq!(payload["limit_price"], "3505");
        assert_eq!(payload["direction"], "buy");
        assert_eq!(payload["order_type"], "limit");
        assert_eq!(payload["time_in_force"], "gtc");
        assert_eq!(payload["label"], "STRAT-PAYLOAD-1");
        assert_eq!(payload["subaccount_id"], 30769);
        assert_eq!(payload["nonce"], "17000000000010");
        let signature = payload["signature"].as_str().unwrap();
        assert!(signature.starts_with("0x"));
        assert_eq!(signature.len(), 2 + 130);
    }

    #[rstest]
    fn test_order_replace_to_derive_payload_falls_back_to_cached_quantity_and_price() {
        let order = build_test_limit_order(OrderSide::Sell, dec!(3501), dec!(0.5), false, false);
        let instrument = sample_perp_instrument();
        let signer = sample_signer();
        let payload = order_replace_to_derive_payload(
            &order,
            &instrument,
            30769,
            sample_wallet(),
            &signer,
            17_000_000_000_011,
            fresh_expiry_secs(),
            sample_module(),
            sample_domain(),
            sample_typehash(),
            dec!(0),
            None,
            None,
            "ord-stale-2",
        )
        .map(to_value)
        .expect("replace payload built");

        assert_eq!(payload["order_id_to_cancel"], "ord-stale-2");
        assert_eq!(payload["amount"], "0.5");
        assert_eq!(payload["limit_price"], "3501");
        assert_eq!(payload["direction"], "sell");
    }

    #[rstest]
    fn test_order_replace_to_derive_payload_market_without_explicit_price_errors() {
        let order = build_test_market_order(OrderSide::Buy, dec!(0.5));
        let instrument = sample_perp_instrument();
        let signer = sample_signer();
        let err = order_replace_to_derive_payload(
            &order,
            &instrument,
            30769,
            sample_wallet(),
            &signer,
            17_000_000_000_012,
            fresh_expiry_secs(),
            sample_module(),
            sample_domain(),
            sample_typehash(),
            dec!(0),
            None,
            None,
            "ord-stale-3",
        )
        .expect_err("market replace without price must error");

        assert!(
            err.to_string().contains("missing limit price"),
            "unexpected error: {err}",
        );
    }

    #[rstest]
    fn test_order_replace_to_derive_payload_rejects_stop_order_before_price_resolution() {
        let order = build_test_stop_market_order();
        let instrument = sample_perp_instrument();
        let signer = sample_signer();
        let err = order_replace_to_derive_payload(
            &order,
            &instrument,
            30769,
            sample_wallet(),
            &signer,
            17_000_000_000_013,
            fresh_expiry_secs(),
            sample_module(),
            sample_domain(),
            sample_typehash(),
            dec!(0),
            None,
            None,
            "ord-stale-4",
        )
        .expect_err("unsupported order type must error");

        assert!(
            err.to_string().contains("UNSUPPORTED_ORDER_TYPE"),
            "unexpected error: {err}",
        );
        assert!(
            !err.to_string().contains("missing limit price"),
            "unexpected error: {err}",
        );
    }
}
