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

//! SBE decoders for Binance Spot user data stream events.
//!
//! Decodes schema 3:5 templates 601 (`BalanceUpdateEvent`), 603 (`ExecutionReportEvent`),
//! 606 (`ListStatusEvent`), and 607 (`OutboundAccountPositionEvent`) into venue structs.
//! Execution reports and account positions convert to Nautilus types in [`super::parse`].
//! The Spot execution client dispatches list lifecycle updates directly.

use ahash::AHashSet;
use anyhow::Context;
use nautilus_serialization::sbe::{GroupSize16Encoding, GroupSizeEncoding, SbeCursor};
use ustr::Ustr;

use super::user_data::{
    BinanceSpotAccountPositionMsg, BinanceSpotBalanceEntry, BinanceSpotBalanceUpdateMsg,
    BinanceSpotExecutionReport, BinanceSpotExecutionType, BinanceSpotListOrder,
    BinanceSpotListStatus,
};
use crate::{
    common::{
        consts::BINANCE_NAUTILUS_SPOT_BROKER_ID,
        encoder::decode_client_order_id,
        enums::{BinanceOrderStatus, BinanceSide, BinanceTimeInForce},
        parse::{parse_micros, sbe_mantissa_to_decimal},
    },
    spot::sbe::spot::{
        ReadBuf, balance_update_event_codec, bool_enum, contingency_type,
        execution_report_event_codec, execution_type, expiry_reason, group_size_encoding_codec,
        list_order_status, list_status_event_codec, list_status_type, message_header_codec,
        order_side, order_status, order_type, outbound_account_position_event_codec, time_in_force,
    },
};

const HEADER_LEN: usize = message_header_codec::ENCODED_LENGTH;
const ACCOUNT_POSITION_BLOCK_LENGTH_V0: usize = 16;
const ACCOUNT_POSITION_BALANCE_BLOCK_LENGTH: usize = 17;
const BALANCE_UPDATE_BLOCK_LENGTH_V0: usize = 25;

// Historical block lengths are not exposed by the generated codec
const EXECUTION_REPORT_BLOCK_LENGTH_V0: usize = 268;
const EXECUTION_REPORT_BLOCK_LENGTH_V1: usize = 281;
const EXECUTION_REPORT_BLOCK_LENGTH_V3: usize = 282;
const EXECUTION_REPORT_VAR_DATA_FIELDS: [&str; 6] = [
    "symbol",
    "client_order_id",
    "orig_client_order_id",
    "commission_asset",
    "reject_reason",
    "counter_symbol",
];

/// Decodes an SBE `ExecutionReportEvent` (template 603) into a [`BinanceSpotExecutionReport`].
///
/// The input buffer must include the 8-byte SBE message header.
///
/// # Errors
///
/// Returns an error if:
/// - The buffer is too short.
/// - The template ID or schema ID does not match.
/// - The declared block length is shorter than the minimum for the message version.
/// - The price, quantity, or commission exponent is the SBE null value (-128).
/// - The execution type or order side is unsupported.
/// - Variable-length data is malformed.
pub fn decode_execution_report(data: &[u8]) -> anyhow::Result<BinanceSpotExecutionReport> {
    if data.len() < HEADER_LEN {
        anyhow::bail!(
            "Buffer too short for SBE header: expected {HEADER_LEN}, was {}",
            data.len()
        );
    }

    let buf = ReadBuf::new(data);
    let block_length = buf.get_u16_at(0);
    let template_id = buf.get_u16_at(2);
    let schema_id = buf.get_u16_at(4);
    let version = buf.get_u16_at(6);

    if template_id != execution_report_event_codec::SBE_TEMPLATE_ID {
        anyhow::bail!(
            "Wrong template ID: expected {}, received {template_id}",
            execution_report_event_codec::SBE_TEMPLATE_ID
        );
    }

    if schema_id != crate::spot::sbe::spot::SBE_SCHEMA_ID {
        anyhow::bail!(
            "Wrong schema ID: expected {}, received {schema_id}",
            crate::spot::sbe::spot::SBE_SCHEMA_ID
        );
    }

    let min_block_len = execution_report_min_block_length(version);
    if usize::from(block_length) < min_block_len {
        anyhow::bail!(
            "SBE execution report block length too short: expected at least {min_block_len}, was {block_length}"
        );
    }

    let min_len = HEADER_LEN + usize::from(block_length);
    if data.len() < min_len {
        anyhow::bail!(
            "Buffer too short for fixed block: expected {min_len}, was {}",
            data.len()
        );
    }

    let mut field_offset = min_len;
    for field in EXECUTION_REPORT_VAR_DATA_FIELDS {
        let Some(length) = data.get(field_offset) else {
            anyhow::bail!(
                "Buffer too short for {field} length: expected {}, was {}",
                field_offset + 1,
                data.len()
            );
        };
        let expected_len = field_offset + 1 + usize::from(*length);
        if data.len() < expected_len {
            anyhow::bail!(
                "Buffer too short for {field}: expected {expected_len}, was {}",
                data.len()
            );
        }
        field_offset = expected_len;
    }

    let mut dec = execution_report_event_codec::ExecutionReportEventDecoder::default().wrap(
        buf,
        HEADER_LEN,
        block_length,
        version,
    );

    let price_exp = dec.price_exponent();
    let qty_exp = dec.qty_exponent();
    let commission_exp = dec.commission_exponent();

    let event_time_us = dec.event_time();
    let transact_time_us = dec.transact_time();
    let order_creation_time_us = dec.order_creation_time();
    let order_id = dec.order_id();
    let trade_id = dec.trade_id().unwrap_or(-1);

    let execution_type = map_execution_type(dec.execution_type())?;
    let order_status = map_order_status(dec.order_status());
    let side = map_side(dec.side())?;
    let time_in_force = map_time_in_force(dec.time_in_force());
    let order_type_str = map_order_type(dec.order_type());
    let expiry_reason = map_expiry_reason(dec.expiry_reason());
    let is_working = dec.is_working() == bool_enum::BoolEnum::True;
    let is_maker = dec.is_maker() == bool_enum::BoolEnum::True;

    let price_mantissa = dec.price();
    let orig_qty_mantissa = dec.orig_qty();
    let stop_price_mantissa = dec.stop_price();
    let last_qty_mantissa = dec.last_qty();
    let last_price_mantissa = dec.last_price();
    let executed_qty_mantissa = dec.executed_qty();
    let cummulative_quote_qty_mantissa = dec.cummulative_quote_qty();
    let commission_mantissa = dec.commission();

    // Variable-length fields must be read in schema order.
    // Each field is converted to an owned String immediately to release the borrow.
    let symbol = {
        let coords = dec.symbol_decoder();
        String::from_utf8_lossy(dec.symbol_slice(coords)).into_owned()
    };

    let client_order_id = {
        let coords = dec.client_order_id_decoder();
        String::from_utf8_lossy(dec.client_order_id_slice(coords)).into_owned()
    };

    let orig_client_order_id = {
        let coords = dec.orig_client_order_id_decoder();
        let s = String::from_utf8_lossy(dec.orig_client_order_id_slice(coords)).into_owned();
        if s.is_empty() { None } else { Some(s) }
    };

    let commission_asset = {
        let coords = dec.commission_asset_decoder();
        let bytes = dec.commission_asset_slice(coords);
        if bytes.is_empty() {
            None
        } else {
            Some(Ustr::from(&String::from_utf8_lossy(bytes)))
        }
    };

    let reject_reason = {
        let coords = dec.reject_reason_decoder();
        String::from_utf8_lossy(dec.reject_reason_slice(coords)).into_owned()
    };

    // counter_symbol - read to advance cursor, not used in venue struct
    let _counter_symbol_coords = dec.counter_symbol_decoder();

    Ok(BinanceSpotExecutionReport {
        event_type: "executionReport".to_string(),
        event_time: us_to_ms(event_time_us),
        symbol: Ustr::from(&symbol),
        client_order_id,
        side,
        order_type: order_type_str.to_string(),
        time_in_force,
        original_qty: mantissa_to_decimal_string(orig_qty_mantissa, qty_exp)?,
        price: mantissa_to_decimal_string(price_mantissa, price_exp)?,
        stop_price: mantissa_to_decimal_string(stop_price_mantissa, price_exp)?,
        execution_type,
        order_status,
        reject_reason,
        order_id,
        last_filled_qty: mantissa_to_decimal_string(last_qty_mantissa, qty_exp)?,
        cumulative_filled_qty: mantissa_to_decimal_string(executed_qty_mantissa, qty_exp)?,
        last_filled_price: mantissa_to_decimal_string(last_price_mantissa, price_exp)?,
        commission: mantissa_to_decimal_string(commission_mantissa, commission_exp)?,
        commission_asset,
        transaction_time: us_to_ms(transact_time_us),
        trade_id,
        is_working,
        is_maker,
        order_creation_time: order_creation_time_us.map_or(0, us_to_ms),
        cumulative_quote_qty: mantissa_to_decimal_string(
            cummulative_quote_qty_mantissa,
            price_exp,
        )?,
        original_client_order_id: orig_client_order_id,
        expiry_reason,
    })
}

/// Decodes Spot SBE template 606, including its complete child group.
///
/// The input includes the SBE header. Timestamps retain microsecond precision.
///
/// # Errors
///
/// Returns an error if framing, schema, timestamps, identifiers, enums, or reject
/// reasons are invalid; children are empty, duplicate, or mismatched; or a rejected
/// list lacks a `RESPONSE` status and venue reason.
pub fn decode_list_status(data: &[u8]) -> anyhow::Result<BinanceSpotListStatus> {
    let mut cursor = SbeCursor::new(data);
    let block_length = cursor.read_u16_le()?;
    let template_id = cursor.read_u16_le()?;
    let schema_id = cursor.read_u16_le()?;
    let version = cursor.read_u16_le()?;
    anyhow::ensure!(
        template_id == list_status_event_codec::SBE_TEMPLATE_ID,
        "Wrong list status template ID: {template_id}"
    );
    anyhow::ensure!(
        schema_id == crate::spot::sbe::spot::SBE_SCHEMA_ID,
        "Wrong list status schema ID: {schema_id}"
    );
    // Binance serves 3:6 on connections requesting 3:5. The list status layout is identical.
    anyhow::ensure!(
        version <= 6,
        "Unsupported list status schema version: {version}"
    );

    let minimum = if version == 0 {
        27
    } else {
        usize::from(list_status_event_codec::SBE_BLOCK_LENGTH)
    };

    anyhow::ensure!(
        usize::from(block_length) >= minimum,
        "List status fixed block is too short: {block_length}"
    );
    cursor.advance(usize::from(block_length))?;
    let group =
        GroupSize16Encoding::decode(cursor.read_bytes(GroupSize16Encoding::ENCODED_LENGTH)?)?;
    anyhow::ensure!(group.block_length >= 8, "List child block is too short");
    anyhow::ensure!(group.num_in_group > 0, "List has no children");

    for _ in 0..group.num_in_group {
        cursor.advance(usize::from(group.block_length))?;
        cursor.read_var_string8_ref()?;
        cursor.read_var_string8_ref()?;
    }

    for _ in 0..3 {
        cursor.read_var_string8_ref()?;
    }

    anyhow::ensure!(cursor.remaining() == 0, "Trailing data after list status");

    let decoder = list_status_event_codec::ListStatusEventDecoder::default().wrap(
        ReadBuf::new(data),
        HEADER_LEN,
        block_length,
        version,
    );
    let event_time_us = decoder.event_time();
    let transaction_time_us = decoder.transact_time();
    parse_micros(event_time_us, "list event time")?;
    parse_micros(transaction_time_us, "list transaction time")?;
    let order_list_id = decoder.order_list_id();
    anyhow::ensure!(order_list_id >= 0, "Invalid order list ID: {order_list_id}");
    let contingency_type = decoder.contingency_type();
    let list_status_type = decoder.list_status_type();
    let list_order_status = decoder.list_order_status();
    anyhow::ensure!(
        matches!(
            contingency_type,
            contingency_type::ContingencyType::Oco | contingency_type::ContingencyType::Oto
        ),
        "Unsupported list contingency type"
    );
    anyhow::ensure!(
        matches!(
            list_status_type,
            list_status_type::ListStatusType::Response
                | list_status_type::ListStatusType::ExecStarted
                | list_status_type::ListStatusType::AllDone
                | list_status_type::ListStatusType::Updated
        ),
        "Unsupported list status type"
    );
    anyhow::ensure!(
        matches!(
            list_order_status,
            list_order_status::ListOrderStatus::Canceling
                | list_order_status::ListOrderStatus::Executing
                | list_order_status::ListOrderStatus::AllDone
                | list_order_status::ListOrderStatus::Reject
        ),
        "Unsupported list order status"
    );
    let subscription_id = decoder.subscription_id();
    let mut children = decoder.orders_decoder();
    let mut orders = Vec::with_capacity(usize::from(group.num_in_group));
    let mut venue_ids = AHashSet::new();
    let mut client_ids = AHashSet::new();

    while children
        .advance()
        .map_err(|e| anyhow::anyhow!("Invalid list child group: {e:?}"))?
        .is_some()
    {
        let order_id = children.order_id();
        anyhow::ensure!(
            order_id >= 0 && venue_ids.insert(order_id),
            "Invalid or duplicate list child order ID: {order_id}"
        );
        let coords = children.symbol_decoder();
        let symbol = std::str::from_utf8(children.symbol_slice(coords))?;
        validate_list_identifier(symbol)?;
        let symbol = Ustr::from(symbol);
        let coords = children.client_order_id_decoder();
        let client_order_id = std::str::from_utf8(children.client_order_id_slice(coords))?;
        validate_list_identifier(client_order_id)?;
        let decoded_id = decode_client_order_id(client_order_id, BINANCE_NAUTILUS_SPOT_BROKER_ID)?;
        anyhow::ensure!(
            client_ids.insert(decoded_id),
            "Duplicate list child client order ID"
        );
        orders.push(BinanceSpotListOrder {
            order_id,
            symbol,
            client_order_id: client_order_id.to_owned(),
        });
    }

    let mut decoder = children
        .parent()
        .map_err(|e| anyhow::anyhow!("Invalid list parent: {e:?}"))?;
    let coords = decoder.symbol_decoder();
    let symbol = std::str::from_utf8(decoder.symbol_slice(coords))?;
    validate_list_identifier(symbol)?;
    let symbol = Ustr::from(symbol);
    anyhow::ensure!(
        orders.iter().all(|order| order.symbol == symbol),
        "List child symbol does not match list symbol"
    );
    let coords = decoder.list_client_order_id_decoder();
    let list_client_order_id =
        std::str::from_utf8(decoder.list_client_order_id_slice(coords))?.to_owned();
    validate_list_identifier(&list_client_order_id)?;
    let coords = decoder.reject_reason_decoder();
    let reject_reason = std::str::from_utf8(decoder.reject_reason_slice(coords))?.to_owned();
    anyhow::ensure!(
        !reject_reason.chars().any(char::is_control),
        "Invalid list reject reason"
    );

    if list_order_status == list_order_status::ListOrderStatus::Reject {
        anyhow::ensure!(
            list_status_type == list_status_type::ListStatusType::Response
                && !reject_reason.trim().is_empty()
                && reject_reason != "NONE",
            "List rejection has no definitive reason"
        );
    }

    Ok(BinanceSpotListStatus {
        event_time_us,
        transaction_time_us,
        order_list_id,
        contingency_type,
        list_status_type,
        list_order_status,
        subscription_id,
        orders,
        symbol,
        list_client_order_id,
        reject_reason,
    })
}

fn validate_list_identifier(value: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !value.trim().is_empty() && !value.chars().any(|c| c.is_whitespace() || c.is_control()),
        "Invalid list identifier"
    );
    Ok(())
}

fn execution_report_min_block_length(version: u16) -> usize {
    match version {
        0 => EXECUTION_REPORT_BLOCK_LENGTH_V0,
        1 | 2 => EXECUTION_REPORT_BLOCK_LENGTH_V1,
        3..=5 => EXECUTION_REPORT_BLOCK_LENGTH_V3,
        _ => usize::from(execution_report_event_codec::SBE_BLOCK_LENGTH),
    }
}

/// Decodes an SBE `OutboundAccountPositionEvent` (template 607) into a
/// [`BinanceSpotAccountPositionMsg`].
///
/// The input buffer must include the 8-byte SBE message header.
///
/// # Errors
///
/// Returns an error if:
/// - The buffer is too short.
/// - The template ID or schema ID does not match.
/// - The balance count exceeds [`crate::spot::sbe::MAX_GROUP_SIZE`].
/// - Message or balance framing is malformed.
/// - A balance mantissa and exponent cannot be converted to a decimal.
///
/// A balance conversion error rejects the whole message; no partial balances are returned.
pub fn decode_account_position(data: &[u8]) -> anyhow::Result<BinanceSpotAccountPositionMsg> {
    if data.len() < HEADER_LEN {
        anyhow::bail!(
            "Buffer too short for SBE header: expected {HEADER_LEN}, was {}",
            data.len()
        );
    }

    let buf = ReadBuf::new(data);
    let block_length = buf.get_u16_at(0);
    let template_id = buf.get_u16_at(2);
    let schema_id = buf.get_u16_at(4);
    let version = buf.get_u16_at(6);

    if template_id != outbound_account_position_event_codec::SBE_TEMPLATE_ID {
        anyhow::bail!(
            "Wrong template ID: expected {}, received {template_id}",
            outbound_account_position_event_codec::SBE_TEMPLATE_ID
        );
    }

    if schema_id != crate::spot::sbe::spot::SBE_SCHEMA_ID {
        anyhow::bail!(
            "Wrong schema ID: expected {}, received {schema_id}",
            crate::spot::sbe::spot::SBE_SCHEMA_ID
        );
    }

    let min_block_len = if version == 0 {
        ACCOUNT_POSITION_BLOCK_LENGTH_V0
    } else {
        usize::from(outbound_account_position_event_codec::SBE_BLOCK_LENGTH)
    };

    if usize::from(block_length) < min_block_len {
        anyhow::bail!(
            "SBE account position block length too short: expected at least {min_block_len}, was {block_length}"
        );
    }

    let min_len = HEADER_LEN + usize::from(block_length);
    if data.len() < min_len {
        anyhow::bail!(
            "Buffer too short for fixed block: expected {min_len}, was {}",
            data.len()
        );
    }

    let group_header_end = min_len + group_size_encoding_codec::ENCODED_LENGTH;
    if data.len() < group_header_end {
        anyhow::bail!(
            "Buffer too short for balances group header: expected {group_header_end}, was {}",
            data.len()
        );
    }

    let entry_block_length = usize::from(buf.get_u16_at(min_len));
    if entry_block_length < ACCOUNT_POSITION_BALANCE_BLOCK_LENGTH {
        anyhow::bail!(
            "SBE balances entry block length too short: expected at least {ACCOUNT_POSITION_BALANCE_BLOCK_LENGTH}, was {entry_block_length}"
        );
    }

    let count = GroupSizeEncoding::decode(&data[min_len..group_header_end])?.num_in_group;
    let mut entry_offset = group_header_end;

    for index in 0..count {
        let entry_end = entry_offset + entry_block_length;
        if data.len() < entry_end {
            anyhow::bail!(
                "Buffer too short for balances entry {index}: expected {entry_end}, was {}",
                data.len()
            );
        }

        entry_offset = validate_asset(data, entry_end)?;
    }

    let dec = outbound_account_position_event_codec::OutboundAccountPositionEventDecoder::default()
        .wrap(buf, HEADER_LEN, block_length, version);

    let event_time_us = dec.event_time();
    let update_time_us = dec.update_time();

    let mut balances_dec = dec.balances_decoder();
    let mut balances = Vec::with_capacity(count as usize);

    while let Some(_idx) = balances_dec
        .advance()
        .map_err(|e| anyhow::anyhow!("Failed to advance balances group: {e:?}"))?
    {
        let exponent = balances_dec.exponent();
        let free_mantissa = balances_dec.free();
        let locked_mantissa = balances_dec.locked();

        let asset_coords = balances_dec.asset_decoder();
        let asset_bytes = balances_dec.asset_slice(asset_coords);
        let asset = Ustr::from(&String::from_utf8_lossy(asset_bytes));
        let free = sbe_mantissa_to_decimal(free_mantissa, exponent)
            .with_context(|| format!("failed to convert free balance for {asset}"))?;
        let locked = sbe_mantissa_to_decimal(locked_mantissa, exponent)
            .with_context(|| format!("failed to convert locked balance for {asset}"))?;

        balances.push(BinanceSpotBalanceEntry {
            asset,
            free,
            locked,
        });
    }

    Ok(BinanceSpotAccountPositionMsg {
        event_type: "outboundAccountPosition".to_string(),
        event_time: us_to_ms(event_time_us),
        last_update_time: us_to_ms(update_time_us),
        balances,
    })
}

/// Decodes an SBE `BalanceUpdateEvent` (template 601) into a [`BinanceSpotBalanceUpdateMsg`].
///
/// The input buffer must include the 8-byte SBE message header.
///
/// # Errors
///
/// Returns an error if:
/// - The buffer is too short.
/// - The template ID or schema ID does not match.
/// - The declared block length is shorter than the minimum for the message version.
/// - The quantity exponent is the SBE null value (-128).
/// - Asset framing is malformed.
pub fn decode_balance_update(data: &[u8]) -> anyhow::Result<BinanceSpotBalanceUpdateMsg> {
    if data.len() < HEADER_LEN {
        anyhow::bail!(
            "Buffer too short for SBE header: expected {HEADER_LEN}, was {}",
            data.len()
        );
    }

    let buf = ReadBuf::new(data);
    let block_length = buf.get_u16_at(0);
    let template_id = buf.get_u16_at(2);
    let schema_id = buf.get_u16_at(4);
    let version = buf.get_u16_at(6);

    if template_id != balance_update_event_codec::SBE_TEMPLATE_ID {
        anyhow::bail!(
            "Wrong template ID: expected {}, received {template_id}",
            balance_update_event_codec::SBE_TEMPLATE_ID
        );
    }

    if schema_id != crate::spot::sbe::spot::SBE_SCHEMA_ID {
        anyhow::bail!(
            "Wrong schema ID: expected {}, received {schema_id}",
            crate::spot::sbe::spot::SBE_SCHEMA_ID
        );
    }

    let min_block_len = if version == 0 {
        BALANCE_UPDATE_BLOCK_LENGTH_V0
    } else {
        usize::from(balance_update_event_codec::SBE_BLOCK_LENGTH)
    };

    if usize::from(block_length) < min_block_len {
        anyhow::bail!(
            "SBE balance update block length too short: expected at least {min_block_len}, was {block_length}"
        );
    }

    let min_len = HEADER_LEN + usize::from(block_length);
    if data.len() < min_len {
        anyhow::bail!(
            "Buffer too short for fixed block: expected {min_len}, was {}",
            data.len()
        );
    }

    validate_asset(data, min_len)?;

    let mut dec = balance_update_event_codec::BalanceUpdateEventDecoder::default().wrap(
        buf,
        HEADER_LEN,
        block_length,
        version,
    );

    let event_time_us = dec.event_time();
    let clear_time_us = dec.clear_time().unwrap_or(0);
    let qty_exponent = dec.qty_exponent();
    let free_qty_delta = dec.free_qty_delta();

    let asset = {
        let coords = dec.asset_decoder();
        String::from_utf8_lossy(dec.asset_slice(coords)).into_owned()
    };

    Ok(BinanceSpotBalanceUpdateMsg {
        event_type: "balanceUpdate".to_string(),
        event_time: us_to_ms(event_time_us),
        asset: Ustr::from(&asset),
        delta: mantissa_to_decimal_string(free_qty_delta, qty_exponent)?,
        clear_time: us_to_ms(clear_time_us),
    })
}

fn validate_asset(data: &[u8], offset: usize) -> anyhow::Result<usize> {
    let Some(length) = data.get(offset) else {
        anyhow::bail!(
            "Buffer too short for asset length: expected {}, was {}",
            offset + 1,
            data.len()
        );
    };

    let expected_len = offset + 1 + usize::from(*length);
    if data.len() < expected_len {
        anyhow::bail!(
            "Buffer too short for asset: expected {expected_len}, was {}",
            data.len()
        );
    }

    Ok(expected_len)
}

fn map_execution_type(
    et: execution_type::ExecutionType,
) -> anyhow::Result<BinanceSpotExecutionType> {
    match et {
        execution_type::ExecutionType::New => Ok(BinanceSpotExecutionType::New),
        execution_type::ExecutionType::Canceled => Ok(BinanceSpotExecutionType::Canceled),
        execution_type::ExecutionType::Replaced => Ok(BinanceSpotExecutionType::Replaced),
        execution_type::ExecutionType::Rejected => Ok(BinanceSpotExecutionType::Rejected),
        execution_type::ExecutionType::Trade => Ok(BinanceSpotExecutionType::Trade),
        execution_type::ExecutionType::Expired => Ok(BinanceSpotExecutionType::Expired),
        execution_type::ExecutionType::TradePrevention => {
            Ok(BinanceSpotExecutionType::TradePrevention)
        }
        _ => anyhow::bail!("Unsupported SBE execution type: {et}"),
    }
}

fn map_order_status(os: order_status::OrderStatus) -> BinanceOrderStatus {
    match os {
        order_status::OrderStatus::New => BinanceOrderStatus::New,
        order_status::OrderStatus::PartiallyFilled => BinanceOrderStatus::PartiallyFilled,
        order_status::OrderStatus::Filled => BinanceOrderStatus::Filled,
        order_status::OrderStatus::Canceled => BinanceOrderStatus::Canceled,
        order_status::OrderStatus::PendingCancel => BinanceOrderStatus::PendingCancel,
        order_status::OrderStatus::Rejected => BinanceOrderStatus::Rejected,
        order_status::OrderStatus::Expired => BinanceOrderStatus::Expired,
        order_status::OrderStatus::ExpiredInMatch => BinanceOrderStatus::ExpiredInMatch,
        _ => BinanceOrderStatus::Unknown,
    }
}

fn map_side(side: order_side::OrderSide) -> anyhow::Result<BinanceSide> {
    match side {
        order_side::OrderSide::Buy => Ok(BinanceSide::Buy),
        order_side::OrderSide::Sell => Ok(BinanceSide::Sell),
        _ => anyhow::bail!("Unsupported SBE order side: {side}"),
    }
}

fn map_time_in_force(tif: time_in_force::TimeInForce) -> BinanceTimeInForce {
    match tif {
        time_in_force::TimeInForce::Gtc => BinanceTimeInForce::Gtc,
        time_in_force::TimeInForce::Ioc => BinanceTimeInForce::Ioc,
        time_in_force::TimeInForce::Fok => BinanceTimeInForce::Fok,
        _ => BinanceTimeInForce::Unknown,
    }
}

fn map_order_type(ot: order_type::OrderType) -> &'static str {
    match ot {
        order_type::OrderType::Market => "MARKET",
        order_type::OrderType::Limit => "LIMIT",
        order_type::OrderType::StopLoss => "STOP_LOSS",
        order_type::OrderType::StopLossLimit => "STOP_LOSS_LIMIT",
        order_type::OrderType::TakeProfit => "TAKE_PROFIT",
        order_type::OrderType::TakeProfitLimit => "TAKE_PROFIT_LIMIT",
        order_type::OrderType::LimitMaker => "LIMIT_MAKER",
        _ => "UNKNOWN",
    }
}

fn map_expiry_reason(reason: expiry_reason::ExpiryReason) -> Option<String> {
    match reason {
        expiry_reason::ExpiryReason::Rejected => Some("REJECTED".to_string()),
        expiry_reason::ExpiryReason::ExchangeCanceled => Some("EXCHANGE_CANCELED".to_string()),
        expiry_reason::ExpiryReason::OcoTrigger => Some("OCO_TRIGGER".to_string()),
        expiry_reason::ExpiryReason::OtoPhaseOneExpired => {
            Some("OTO_PHASE_ONE_EXPIRED".to_string())
        }
        expiry_reason::ExpiryReason::UnfilledIocQuantityExpired => {
            Some("UNFILLED_IOC_QUANTITY_EXPIRED".to_string())
        }
        expiry_reason::ExpiryReason::UnfilledFokOrderExpired => {
            Some("UNFILLED_FOK_ORDER_EXPIRED".to_string())
        }
        expiry_reason::ExpiryReason::InsufficientLiquidity => {
            Some("INSUFFICIENT_LIQUIDITY".to_string())
        }
        expiry_reason::ExpiryReason::ExecutionRulePriceRangeExceeded => {
            Some("EXECUTION_RULE_PRICE_RANGE_EXCEEDED".to_string())
        }
        expiry_reason::ExpiryReason::NonRepresentable => Some("NON_REPRESENTABLE".to_string()),
        expiry_reason::ExpiryReason::NullVal => None,
    }
}

/// Converts an SBE microsecond timestamp to a JSON millisecond timestamp.
#[inline]
fn us_to_ms(us: i64) -> i64 {
    if us < 0 { us } else { us / 1_000 }
}

/// Converts a mantissa + exponent pair to a decimal string without floating-point.
///
/// SBE encodes numeric values as `mantissa * 10^exponent`. For exponent = -2
/// and mantissa = 250000, the result is "2500.00".
fn mantissa_to_decimal_string(mantissa: i64, exponent: i8) -> anyhow::Result<String> {
    if exponent == i8::MIN {
        anyhow::bail!("Invalid SBE decimal exponent: {exponent} is null");
    }

    let decimal_places = usize::from(exponent.unsigned_abs());

    if mantissa == 0 {
        if exponent >= 0 {
            return Ok("0".to_string());
        }
        let mut s = "0.".to_string();
        for _ in 0..decimal_places {
            s.push('0');
        }

        return Ok(s);
    }

    let negative = mantissa < 0;
    let abs_mantissa = mantissa.unsigned_abs();
    let digits = abs_mantissa.to_string();

    let result = if exponent >= 0 {
        let mut s = digits;
        for _ in 0..exponent {
            s.push('0');
        }
        s
    } else if digits.len() <= decimal_places {
        let padding = decimal_places - digits.len();
        let mut s = "0.".to_string();
        for _ in 0..padding {
            s.push('0');
        }
        s.push_str(&digits);
        s
    } else {
        let split_pos = digits.len() - decimal_places;
        let mut s = digits[..split_pos].to_string();
        s.push('.');
        s.push_str(&digits[split_pos..]);
        s
    };

    if negative {
        Ok(format!("-{result}"))
    } else {
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use nautilus_core::UnixNanos;
    use nautilus_model::identifiers::{AccountId, InstrumentId};
    use rstest::rstest;
    use rust_decimal::Decimal;

    use super::*;
    use crate::spot::{
        sbe::spot::{
            WriteBuf, bool_enum::BoolEnum, execution_type::ExecutionType, floor, match_type,
            order_capacity, order_side::OrderSide, order_status::OrderStatus,
            order_type::OrderType as SbeOrderType, peg_offset_type, peg_price_type,
            self_trade_prevention_mode::SelfTradePreventionMode,
            time_in_force::TimeInForce as SbeTif,
        },
        websocket::trading::parse::parse_spot_exec_report_to_order_status,
    };

    #[expect(clippy::too_many_arguments)]
    fn encode_execution_report(
        symbol: &str,
        client_order_id: &str,
        order_id: i64,
        trade_id: Option<i64>,
        side: OrderSide,
        order_type: SbeOrderType,
        tif: SbeTif,
        exec_type: ExecutionType,
        status: OrderStatus,
        price_exp: i8,
        qty_exp: i8,
        commission_exp: i8,
        price_mantissa: i64,
        orig_qty_mantissa: i64,
        stop_price_mantissa: i64,
        last_qty_mantissa: i64,
        last_price_mantissa: i64,
        executed_qty_mantissa: i64,
        cumm_quote_qty_mantissa: i64,
        commission_mantissa: i64,
        commission_asset: &str,
        is_maker: bool,
        is_working: bool,
        event_time_us: i64,
        transact_time_us: i64,
        order_creation_time_us: Option<i64>,
        expiry_reason: expiry_reason::ExpiryReason,
    ) -> Vec<u8> {
        let var_data_len = 6 + symbol.len() + client_order_id.len() + commission_asset.len();
        let total = 8 + execution_report_event_codec::SBE_BLOCK_LENGTH as usize + var_data_len;
        let mut buf_vec = vec![0_u8; total];

        let buf = WriteBuf::new(buf_vec.as_mut_slice());
        let enc = execution_report_event_codec::ExecutionReportEventEncoder::default()
            .wrap(buf, HEADER_LEN);
        let mut header = enc.header(0);
        let mut enc = header.parent().unwrap();

        enc.event_time(event_time_us);
        enc.transact_time(transact_time_us);
        enc.price_exponent(price_exp);
        enc.qty_exponent(qty_exp);
        enc.commission_exponent(commission_exp);
        enc.order_creation_time(order_creation_time_us.unwrap_or(i64::MIN));
        enc.working_time(i64::MIN); // null
        enc.order_id(order_id);
        enc.order_list_id(i64::MIN); // null
        enc.orig_qty(orig_qty_mantissa);
        enc.price(price_mantissa);
        enc.orig_quote_order_qty(0);
        enc.iceberg_qty(0);
        enc.stop_price(stop_price_mantissa);
        enc.order_type(order_type);
        enc.side(side);
        enc.time_in_force(tif);
        enc.execution_type(exec_type);
        enc.order_status(status);
        enc.trade_id(trade_id.unwrap_or(i64::MIN));
        enc.execution_id(0);
        enc.executed_qty(executed_qty_mantissa);
        enc.cummulative_quote_qty(cumm_quote_qty_mantissa);
        enc.last_qty(last_qty_mantissa);
        enc.last_price(last_price_mantissa);
        enc.quote_qty(0);
        enc.commission(commission_mantissa);
        enc.is_working(if is_working {
            BoolEnum::True
        } else {
            BoolEnum::False
        });
        enc.is_maker(if is_maker {
            BoolEnum::True
        } else {
            BoolEnum::False
        });
        enc.is_best_match(BoolEnum::False);
        enc.match_type(match_type::MatchType::default());
        enc.self_trade_prevention_mode(SelfTradePreventionMode::default());
        enc.order_capacity(order_capacity::OrderCapacity::default());
        enc.working_floor(floor::Floor::default());
        enc.used_sor(BoolEnum::False);
        enc.alloc_id(i64::MIN);
        enc.trailing_delta(u64::MAX);
        enc.trailing_time(i64::MIN);
        enc.trade_group_id(i64::MIN);
        enc.prevented_qty(0);
        enc.last_prevented_qty(i64::MIN);
        enc.prevented_match_id(i64::MIN);
        enc.prevented_execution_qty(i64::MIN);
        enc.prevented_execution_price(i64::MIN);
        enc.prevented_execution_quote_qty(i64::MIN);
        enc.strategy_type(i32::MIN);
        enc.strategy_id(i64::MIN);
        enc.counter_order_id(i64::MIN);
        enc.subscription_id(0xffff); // null
        enc.peg_price_type(peg_price_type::PegPriceType::default());
        enc.peg_offset_type(peg_offset_type::PegOffsetType::default());
        enc.peg_offset_value(0xff); // null
        enc.pegged_price(i64::MIN);
        enc.expiry_reason(expiry_reason);

        // Variable-length fields in order
        enc.symbol(symbol);
        enc.client_order_id(client_order_id);
        enc.orig_client_order_id("");
        enc.commission_asset(commission_asset);
        enc.reject_reason("");
        enc.counter_symbol("");

        buf_vec
    }

    fn encode_bounds_execution_report() -> Vec<u8> {
        encode_execution_report(
            "SYMBOL1",
            "CLIENT2",
            12_345_678,
            Some(87_654_321),
            OrderSide::Buy,
            SbeOrderType::Limit,
            SbeTif::Gtc,
            ExecutionType::Trade,
            OrderStatus::Filled,
            -2,
            -5,
            -8,
            123_456,
            234_567,
            345_678,
            456_789,
            567_891,
            678_912,
            789_123,
            891_234,
            "ASSET3",
            true,
            false,
            1_709_654_400_123_456,
            1_709_654_400_234_567,
            Some(1_709_654_400_345_678),
            expiry_reason::ExpiryReason::NullVal,
        )
    }

    fn encode_account_position(
        event_time_us: i64,
        update_time_us: i64,
        balances: &[(&str, i8, i64, i64)], // (asset, exponent, free, locked)
    ) -> Vec<u8> {
        let var_data_len: usize = balances.iter().map(|(a, _, _, _)| 1 + a.len()).sum();
        let total = 8 + 18 + 6 + (balances.len() * 17) + var_data_len;
        let mut buf_vec = vec![0_u8; total];

        let buf = WriteBuf::new(buf_vec.as_mut_slice());
        let enc =
            outbound_account_position_event_codec::OutboundAccountPositionEventEncoder::default()
                .wrap(buf, HEADER_LEN);
        let mut header = enc.header(0);
        let mut enc = header.parent().unwrap();

        enc.event_time(event_time_us);
        enc.update_time(update_time_us);
        enc.subscription_id(0xffff); // null

        let balances_enc =
            outbound_account_position_event_codec::encoder::BalancesEncoder::default();
        let mut bal_enc = enc.balances_encoder(balances.len() as u32, balances_enc);

        for (asset, exponent, free, locked) in balances {
            bal_enc.advance().unwrap();
            bal_enc.exponent(*exponent);
            bal_enc.free(*free);
            bal_enc.locked(*locked);
            bal_enc.asset(asset);
        }

        buf_vec
    }

    #[rstest]
    #[case::executing(false)]
    #[case::rejected(true)]
    fn test_decode_list_status_exact_fixture(
        #[case] rejected: bool,
        #[values(5_u16, 6)] version: u16,
    ) {
        let name = if rejected { "rejected" } else { "executing" };
        let mut data = crate::common::testing::load_fixture_bytes(&format!(
            "spot/user_data_sbe/list_status_{name}.sbe"
        ));
        data[6..8].copy_from_slice(&version.to_le_bytes());
        let msg = decode_list_status(&data).unwrap();
        assert_eq!(
            msg,
            BinanceSpotListStatus {
                event_time_us: 1_734_300_000_123_456,
                transaction_time_us: 1_734_300_000_111_222,
                order_list_id: 4401,
                contingency_type: contingency_type::ContingencyType::Oco,
                list_status_type: if rejected {
                    list_status_type::ListStatusType::Response
                } else {
                    list_status_type::ListStatusType::ExecStarted
                },
                list_order_status: if rejected {
                    list_order_status::ListOrderStatus::Reject
                } else {
                    list_order_status::ListOrderStatus::Executing
                },
                subscription_id: Some(7),
                orders: vec![
                    BinanceSpotListOrder {
                        order_id: 71001,
                        symbol: Ustr::from("BTCUSDT"),
                        client_order_id: "list-child-a".to_owned()
                    },
                    BinanceSpotListOrder {
                        order_id: 72002,
                        symbol: Ustr::from("BTCUSDT"),
                        client_order_id: "list-child-b".to_owned()
                    },
                ],
                symbol: Ustr::from("BTCUSDT"),
                list_client_order_id: "list-4401".to_owned(),
                reject_reason: if rejected {
                    "INSUFFICIENT_BALANCES"
                } else {
                    "NONE"
                }
                .to_owned(),
            }
        );
    }

    #[rstest]
    fn test_decode_list_status_rejects_every_truncation() {
        for name in ["executing", "rejected"] {
            let data = crate::common::testing::load_fixture_bytes(&format!(
                "spot/user_data_sbe/list_status_{name}.sbe"
            ));

            for length in 0..data.len() {
                assert!(
                    decode_list_status(&data[..length]).is_err(),
                    "Accepted {name} truncation at {length}"
                );
            }
        }
    }

    #[rstest]
    #[case::template(2, 607_u16)]
    #[case::schema(4, 2)]
    #[case::version(6, 7)]
    #[case::block(0, 28)]
    #[case::child_block(37, 7)]
    #[case::empty_group(39, 0)]
    #[case::excessive_count(39, u16::MAX)]
    fn test_decode_list_status_rejects_header(#[case] offset: usize, #[case] value: u16) {
        let mut data = crate::common::testing::load_fixture_bytes(
            "spot/user_data_sbe/list_status_executing.sbe",
        );
        data[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
        assert!(decode_list_status(&data).is_err());
    }

    #[rstest]
    #[case::event_negative(8, -1_i64)]
    #[case::event_null(8, i64::MIN)]
    #[case::event_overflow(8, i64::MAX)]
    #[case::transaction_negative(16, -1)]
    #[case::transaction_overflow(16, i64::MAX)]
    #[case::list_id(24, -1)]
    #[case::child_id(41, -1)]
    fn test_decode_list_status_rejects_numeric_fields(#[case] offset: usize, #[case] value: i64) {
        let mut data = crate::common::testing::load_fixture_bytes(
            "spot/user_data_sbe/list_status_executing.sbe",
        );
        data[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        assert!(decode_list_status(&data).is_err());
    }

    #[rstest]
    #[case::contingency(32)]
    #[case::status_type(33)]
    #[case::order_status(34)]
    #[case::symbol_utf8(50)]
    #[case::client_utf8(58)]
    fn test_decode_list_status_rejects_unknown_enum_or_invalid_utf8(#[case] offset: usize) {
        let mut data = crate::common::testing::load_fixture_bytes(
            "spot/user_data_sbe/list_status_executing.sbe",
        );
        data[offset] = 255;
        assert!(decode_list_status(&data).is_err());
    }

    #[rstest]
    #[case::duplicate_venue("venue")]
    #[case::duplicate_client("client")]
    #[case::mismatched_symbol("symbol")]
    #[case::empty_client("empty")]
    #[case::broker_id("broker")]
    #[case::trailing("trailing")]
    fn test_decode_list_status_rejects_malformed_children(#[case] field: &str) {
        let mut data = crate::common::testing::load_fixture_bytes(
            "spot/user_data_sbe/list_status_executing.sbe",
        );

        match field {
            "venue" => {
                let id = data[41..49].to_vec();
                data[70..78].copy_from_slice(&id);
            }
            "client" => {
                let id = data[58..70].to_vec();
                data[87..99].copy_from_slice(&id);
            }
            "symbol" => data[79] = b'E',
            "empty" => data[58] = b' ',
            "broker" => {
                data[58..70].copy_from_slice(b"x-TD67BGP9-?");
            }
            "trailing" => data.push(0),
            _ => unreachable!(),
        }

        assert!(decode_list_status(&data).is_err());
    }

    #[rstest]
    #[case::empty("")]
    #[case::none("NONE")]
    #[case::whitespace(" ")]
    #[case::control("bad\nreason")]
    fn test_decode_list_status_rejects_invalid_rejection_reason(#[case] reason: &str) {
        let mut data = crate::common::testing::load_fixture_bytes(
            "spot/user_data_sbe/list_status_rejected.sbe",
        );
        let suffix = "INSUFFICIENT_BALANCES";
        data.truncate(data.len() - suffix.len() - 1);
        data.push(reason.len() as u8);
        data.extend_from_slice(reason.as_bytes());
        let error = decode_list_status(&data).unwrap_err();
        assert_eq!(
            error.to_string(),
            if reason.contains('\n') {
                "Invalid list reject reason"
            } else {
                "List rejection has no definitive reason"
            }
        );
    }

    #[rstest]
    #[case::v0(0, None)]
    #[case::v1(1, Some(7))]
    #[case::null_subscription(5, None)]
    fn test_decode_list_status_versions(#[case] version: u16, #[case] subscription: Option<u16>) {
        let mut data = crate::common::testing::load_fixture_bytes(
            "spot/user_data_sbe/list_status_executing.sbe",
        );
        data[6..8].copy_from_slice(&version.to_le_bytes());
        if version == 0 {
            data[0..2].copy_from_slice(&27_u16.to_le_bytes());
            data.drain(35..37);
        } else if subscription.is_none() {
            data[35..37].copy_from_slice(&u16::MAX.to_le_bytes());
        }

        assert_eq!(
            decode_list_status(&data).unwrap().subscription_id,
            subscription
        );
    }

    #[rstest]
    fn test_mantissa_to_decimal_string_basic() {
        assert_eq!(mantissa_to_decimal_string(250_000, -2).unwrap(), "2500.00");
        assert_eq!(
            mantissa_to_decimal_string(100_000_000, -8).unwrap(),
            "1.00000000"
        );
        assert_eq!(mantissa_to_decimal_string(0, -8).unwrap(), "0.00000000");
        assert_eq!(mantissa_to_decimal_string(0, 0).unwrap(), "0");
        assert_eq!(mantissa_to_decimal_string(42, 0).unwrap(), "42");
        assert_eq!(mantissa_to_decimal_string(42, 2).unwrap(), "4200");
        assert_eq!(mantissa_to_decimal_string(5, -3).unwrap(), "0.005");
        assert_eq!(
            mantissa_to_decimal_string(-250_000, -2).unwrap(),
            "-2500.00"
        );
        assert_eq!(
            mantissa_to_decimal_string(i64::MIN, -2).unwrap(),
            "-92233720368547758.08"
        );
    }

    #[rstest]
    fn test_mantissa_to_decimal_string_wire_domain(
        #[values(i64::MIN, -250_000, -1, 0, 1, 250_000, i64::MAX)] mantissa: i64,
    ) {
        for exponent in i8::MIN..=i8::MAX {
            let result = mantissa_to_decimal_string(mantissa, exponent);

            if exponent == i8::MIN {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "Invalid SBE decimal exponent: -128 is null"
                );
            } else {
                assert!(result.unwrap().len() <= 147);
            }
        }

        let largest = mantissa_to_decimal_string(i64::MIN, i8::MAX).unwrap();
        let smallest = mantissa_to_decimal_string(-1, -127).unwrap();

        assert_eq!(largest, format!("-9223372036854775808{}", "0".repeat(127)));
        assert_eq!(smallest, format!("-0.{}1", "0".repeat(126)));
    }

    #[rstest]
    #[case::typical_price(250_000_i64, -2_i8, "2500.00")]
    #[case::btc_one(100_000_000_i64, -8_i8, "1.00000000")]
    #[case::zero_negative_exp(0_i64, -8_i8, "0")]
    #[case::zero_zero_exp(0_i64, 0_i8, "0")]
    #[case::whole_no_scale(42_i64, 0_i8, "42")]
    #[case::positive_exponent(42_i64, 2_i8, "4200")]
    #[case::small_fractional(5_i64, -3_i8, "0.005")]
    #[case::negative_mantissa(-250_000_i64, -2_i8, "-2500.00")]
    #[case::large_positive_exponent(1_i64, 9_i8, "1000000000")]
    #[case::exponent_beyond_i64_power(1_i64, 19_i8, "10000000000000000000")]
    #[case::max_decimal_scale(1_i64, -28_i8, "0.0000000000000000000000000001")]
    #[case::zero_with_large_exponent(0_i64, i8::MAX, "0")]
    fn test_mantissa_to_decimal_parametrized(
        #[case] mantissa: i64,
        #[case] exponent: i8,
        #[case] expected: &str,
    ) {
        let result = sbe_mantissa_to_decimal(mantissa, exponent).unwrap();
        assert_eq!(result, Decimal::from_str_exact(expected).unwrap());
    }

    #[rstest]
    #[case::scale_above_max(1_i64, -29_i8)]
    #[case::min_exponent(1_i64, i8::MIN)]
    #[case::value_overflow(1_i64, 29_i8)]
    #[case::product_overflow(i64::MAX, 18_i8)]
    fn test_mantissa_to_decimal_out_of_range_returns_error(
        #[case] mantissa: i64,
        #[case] exponent: i8,
    ) {
        let err = sbe_mantissa_to_decimal(mantissa, exponent).unwrap_err();

        assert!(err.to_string().contains(&exponent.to_string()));
    }

    #[rstest]
    #[case::scale_above_max(-29_i8, 1_i64)]
    #[case::min_exponent(i8::MIN, 1_i64)]
    #[case::positive_overflow(29_i8, 1_i64)]
    #[case::product_overflow(18_i8, i64::MAX)]
    fn test_decode_account_position_rejects_unrepresentable_balance(
        #[case] exponent: i8,
        #[case] mantissa: i64,
    ) {
        let data = encode_account_position(
            1_709_654_400_000_000,
            1_709_654_400_000_000,
            &[
                ("BTC", -8, 100_000_000, 0),
                ("ETH", exponent, mantissa, mantissa),
            ],
        );

        let err = decode_account_position(&data).unwrap_err();
        let message = format!("{err:#}");

        assert!(message.contains("ETH"), "{message}");
        assert!(message.contains(&exponent.to_string()), "{message}");
    }

    #[rstest]
    #[case::free_overflow(i64::MAX, 1_i64)]
    #[case::locked_overflow(1_i64, i64::MAX)]
    fn test_decode_account_position_rejects_one_sided_overflow(
        #[case] free: i64,
        #[case] locked: i64,
    ) {
        let data = encode_account_position(
            1_709_654_400_000_000,
            1_709_654_400_000_000,
            &[("ETH", 10, free, locked)],
        );

        let err = decode_account_position(&data).unwrap_err();
        let message = format!("{err:#}");

        assert!(message.contains("ETH"), "{message}");
        assert!(message.contains("10"), "{message}");
    }

    #[rstest]
    fn test_decode_account_position_positive_exponent_is_exact() {
        let data = encode_account_position(
            1_709_654_400_000_000,
            1_709_654_400_000_000,
            &[("BTC", 2, 42, 7)],
        );

        let msg = decode_account_position(&data).unwrap();

        assert_eq!(msg.balances.len(), 1);
        assert_eq!(msg.balances[0].free, Decimal::from(4_200));
        assert_eq!(msg.balances[0].locked, Decimal::from(700));
    }

    #[rstest]
    #[case::rejected(expiry_reason::ExpiryReason::Rejected, Some("REJECTED"))]
    #[case::exchange_canceled(
        expiry_reason::ExpiryReason::ExchangeCanceled,
        Some("EXCHANGE_CANCELED")
    )]
    #[case::oco_trigger(expiry_reason::ExpiryReason::OcoTrigger, Some("OCO_TRIGGER"))]
    #[case::oto_phase_one_expired(
        expiry_reason::ExpiryReason::OtoPhaseOneExpired,
        Some("OTO_PHASE_ONE_EXPIRED")
    )]
    #[case::unfilled_ioc_quantity_expired(
        expiry_reason::ExpiryReason::UnfilledIocQuantityExpired,
        Some("UNFILLED_IOC_QUANTITY_EXPIRED")
    )]
    #[case::unfilled_fok_order_expired(
        expiry_reason::ExpiryReason::UnfilledFokOrderExpired,
        Some("UNFILLED_FOK_ORDER_EXPIRED")
    )]
    #[case::insufficient_liquidity(
        expiry_reason::ExpiryReason::InsufficientLiquidity,
        Some("INSUFFICIENT_LIQUIDITY")
    )]
    #[case::execution_rule_price_range_exceeded(
        expiry_reason::ExpiryReason::ExecutionRulePriceRangeExceeded,
        Some("EXECUTION_RULE_PRICE_RANGE_EXCEEDED")
    )]
    #[case::non_representable(
        expiry_reason::ExpiryReason::NonRepresentable,
        Some("NON_REPRESENTABLE")
    )]
    #[case::null_val(expiry_reason::ExpiryReason::NullVal, None)]
    fn test_map_expiry_reason(
        #[case] reason: expiry_reason::ExpiryReason,
        #[case] expected: Option<&str>,
    ) {
        let result = map_expiry_reason(reason);

        assert_eq!(result.as_deref(), expected);
    }

    #[rstest]
    fn test_decode_execution_report_new_limit() {
        let data = encode_execution_report(
            "ETHUSDT",
            "O-20200101-000000-000-000-0",
            12_345_678,
            None, // no trade
            OrderSide::Buy,
            SbeOrderType::Limit,
            SbeTif::Gtc,
            ExecutionType::New,
            OrderStatus::New,
            -2,      // price_exp
            -5,      // qty_exp
            -8,      // commission_exp
            250_000, // price = 2500.00
            100_000, // orig_qty = 1.00000
            0,       // stop_price
            0,       // last_qty
            0,       // last_price
            0,       // executed_qty
            0,       // cumm_quote_qty
            0,       // commission
            "",      // no commission asset yet
            false,
            true,                  // is_working
            1_709_654_400_000_000, // event_time_us
            1_709_654_400_000_000, // transact_time_us
            Some(1_709_654_400_000_000),
            expiry_reason::ExpiryReason::NullVal,
        );

        let report = decode_execution_report(&data).unwrap();

        assert_eq!(report.symbol, "ETHUSDT");
        assert_eq!(report.client_order_id, "O-20200101-000000-000-000-0");
        assert_eq!(report.order_id, 12_345_678);
        assert_eq!(report.side, BinanceSide::Buy);
        assert_eq!(report.order_type, "LIMIT");
        assert_eq!(report.time_in_force, BinanceTimeInForce::Gtc);
        assert_eq!(report.execution_type, BinanceSpotExecutionType::New);
        assert_eq!(report.order_status, BinanceOrderStatus::New);
        assert_eq!(report.price, "2500.00");
        assert_eq!(report.original_qty, "1.00000");
        assert_eq!(report.trade_id, -1);
        assert!(report.is_working);
        assert!(!report.is_maker);
        assert_eq!(report.event_time, 1_709_654_400_000);
        assert_eq!(report.transaction_time, 1_709_654_400_000);
        assert!(report.expiry_reason.is_none());
    }

    #[rstest]
    fn test_decode_execution_report_expiry_reason() {
        let data = encode_execution_report(
            "ETHUSDT",
            "O-20200101-000000-000-000-0",
            12_345_678,
            None,
            OrderSide::Buy,
            SbeOrderType::Limit,
            SbeTif::Ioc,
            ExecutionType::Expired,
            OrderStatus::Expired,
            -2,
            -5,
            -8,
            250_000,
            100_000,
            0,
            0,
            0,
            0,
            0,
            0,
            "",
            false,
            false,
            1_709_654_400_000_000,
            1_709_654_400_000_000,
            Some(1_709_654_400_000_000),
            expiry_reason::ExpiryReason::InsufficientLiquidity,
        );

        let report = decode_execution_report(&data).unwrap();

        assert_eq!(report.execution_type, BinanceSpotExecutionType::Expired);
        assert_eq!(report.order_status, BinanceOrderStatus::Expired);
        assert_eq!(
            report.expiry_reason.as_deref(),
            Some("INSUFFICIENT_LIQUIDITY")
        );
    }

    #[rstest]
    fn test_decode_execution_report_trade_fill() {
        let data = encode_execution_report(
            "ETHUSDT",
            "O-20200101-000000-000-000-0",
            12_345_678,
            Some(98_765_432),
            OrderSide::Buy,
            SbeOrderType::Limit,
            SbeTif::Gtc,
            ExecutionType::Trade,
            OrderStatus::Filled,
            -2,          // price_exp
            -8,          // qty_exp
            -8,          // commission_exp
            250_000,     // price = 2500.00
            100_000_000, // orig_qty = 1.00000000
            0,           // stop_price
            100_000_000, // last_qty = 1.00000000
            250_000,     // last_price = 2500.00 (uses price_exp)
            100_000_000, // executed_qty = 1.00000000
            250_000,     // cumm_quote_qty = 2500.00
            250_000,     // commission = 0.00250000
            "USDT",
            true, // is_maker
            false,
            1_709_654_400_000_000,
            1_709_654_400_000_000,
            Some(1_709_654_400_000_000),
            expiry_reason::ExpiryReason::NullVal,
        );

        let report = decode_execution_report(&data).unwrap();

        let status = parse_spot_exec_report_to_order_status(
            &report,
            InstrumentId::from("ETHUSDT.BINANCE"),
            2,
            8,
            AccountId::from("BINANCE-001"),
            false,
            UnixNanos::default(),
        )
        .unwrap();

        assert_eq!(report.execution_type, BinanceSpotExecutionType::Trade);
        assert_eq!(report.order_status, BinanceOrderStatus::Filled);
        assert_eq!(report.trade_id, 98_765_432);
        assert_eq!(report.last_filled_qty, "1.00000000");
        assert_eq!(report.last_filled_price, "2500.00");
        assert_eq!(report.cumulative_quote_qty, "2500.00");
        assert_eq!(status.avg_px.unwrap().to_string(), "2500.00");
        assert_eq!(report.commission_asset, Some(Ustr::from("USDT")));
        assert!(report.is_maker);
    }

    #[rstest]
    fn test_decode_execution_report_canceled() {
        let data = encode_execution_report(
            "BTCUSDT",
            "O-20200101-000000-000-000-1",
            99999,
            None,
            OrderSide::Sell,
            SbeOrderType::Limit,
            SbeTif::Gtc,
            ExecutionType::Canceled,
            OrderStatus::Canceled,
            -2,
            -8,
            -8,
            5_000_000,  // price = 50000.00
            10_000_000, // orig_qty = 0.10000000
            0,
            0,
            0,
            0,
            0,
            0,
            "",
            false,
            false,
            1_709_654_400_000_000,
            1_709_654_400_000_000,
            Some(1_709_654_400_000_000),
            expiry_reason::ExpiryReason::NullVal,
        );

        let report = decode_execution_report(&data).unwrap();

        assert_eq!(report.execution_type, BinanceSpotExecutionType::Canceled);
        assert_eq!(report.order_status, BinanceOrderStatus::Canceled);
        assert_eq!(report.symbol, "BTCUSDT");
        assert_eq!(report.side, BinanceSide::Sell);
    }

    #[rstest]
    fn test_decode_execution_report_stop_loss_limit() {
        let data = encode_execution_report(
            "ETHUSDT",
            "O-20200101-000000-000-000-1",
            12_345_679,
            None,
            OrderSide::Sell,
            SbeOrderType::StopLossLimit,
            SbeTif::Gtc,
            ExecutionType::New,
            OrderStatus::New,
            -2,
            -5,
            -8,
            240_000, // price = 2400.00
            100_000, // orig_qty = 1.00000
            245_000, // stop_price = 2450.00
            0,
            0,
            0,
            0,
            0,
            "",
            false,
            true,
            1_709_654_400_000_000,
            1_709_654_400_000_000,
            Some(1_709_654_400_000_000),
            expiry_reason::ExpiryReason::NullVal,
        );

        let report = decode_execution_report(&data).unwrap();

        assert_eq!(report.order_type, "STOP_LOSS_LIMIT");
        assert_eq!(report.price, "2400.00");
        assert_eq!(report.stop_price, "2450.00");
    }

    #[rstest]
    fn test_decode_execution_report_truncated_header() {
        let data = vec![0_u8; 5];
        let err = decode_execution_report(&data).unwrap_err();
        assert!(err.to_string().contains("too short for SBE header"));
    }

    #[rstest]
    fn test_decode_execution_report_rejects_truncated_variable_data() {
        let data = encode_bounds_execution_report();
        let lengths = ["SYMBOL1".len(), "CLIENT2".len(), 0, "ASSET3".len(), 0, 0];
        let mut offset = HEADER_LEN + usize::from(execution_report_event_codec::SBE_BLOCK_LENGTH);

        for (field, length) in EXECUTION_REPORT_VAR_DATA_FIELDS.into_iter().zip(lengths) {
            let err = decode_execution_report(&data[..offset]).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "Buffer too short for {field} length: expected {}, was {offset}",
                    offset + 1
                )
            );

            if length > 0 {
                let truncated_len = offset + length;
                let expected_len = offset + 1 + length;
                let err = decode_execution_report(&data[..truncated_len]).unwrap_err();
                assert_eq!(
                    err.to_string(),
                    format!(
                        "Buffer too short for {field}: expected {expected_len}, was {truncated_len}"
                    )
                );
            }

            offset += 1 + length;
        }
    }

    #[rstest]
    fn test_decode_execution_report_rejects_short_declared_block() {
        let mut data = encode_bounds_execution_report();
        let block_length = execution_report_event_codec::SBE_BLOCK_LENGTH - 1;
        data[..2].copy_from_slice(&block_length.to_le_bytes());

        let err = decode_execution_report(&data).unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "SBE execution report block length too short: expected at least {EXECUTION_REPORT_BLOCK_LENGTH_V3}, was {block_length}"
            )
        );
    }

    #[rstest]
    #[case::price(16)]
    #[case::qty(17)]
    #[case::commission(18)]
    fn test_decode_execution_report_rejects_null_exponent(
        #[case] offset: usize,
        #[values(0, 1)] mantissa: i64,
    ) {
        let mut data = encode_bounds_execution_report();
        let buf = WriteBuf::new(&mut data);
        let mut enc = execution_report_event_codec::ExecutionReportEventEncoder::default()
            .wrap(buf, HEADER_LEN);
        enc.price(mantissa);
        enc.stop_price(mantissa);
        enc.last_price(mantissa);
        enc.orig_qty(mantissa);
        enc.last_qty(mantissa);
        enc.executed_qty(mantissa);
        enc.cummulative_quote_qty(mantissa);
        enc.commission(mantissa);
        data[HEADER_LEN + offset] = i8::MIN.to_le_bytes()[0];

        let err = decode_execution_report(&data).unwrap_err();

        assert_eq!(
            err.to_string(),
            "Invalid SBE decimal exponent: -128 is null"
        );
    }

    #[rstest]
    fn test_decode_execution_report_quote_uses_price_exponent() {
        let mut data = encode_bounds_execution_report();
        let buf = WriteBuf::new(&mut data);
        let mut enc = execution_report_event_codec::ExecutionReportEventEncoder::default()
            .wrap(buf, HEADER_LEN);
        enc.price_exponent(-64);
        enc.qty_exponent(-64);
        enc.cummulative_quote_qty(1);

        let report = decode_execution_report(&data).unwrap();

        assert_eq!(
            report.cumulative_quote_qty,
            format!("0.{}1", "0".repeat(63))
        );
    }

    #[rstest]
    fn test_decode_execution_report_rejects_short_version_2_block() {
        let mut data = crate::common::testing::load_fixture_bytes(
            "spot/user_data_sbe/mainnet/execution_report_event_1.sbe",
        );
        let block_length = EXECUTION_REPORT_BLOCK_LENGTH_V1 as u16 - 1;
        data[..2].copy_from_slice(&block_length.to_le_bytes());

        let err = decode_execution_report(&data).unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "SBE execution report block length too short: expected at least {EXECUTION_REPORT_BLOCK_LENGTH_V1}, was {block_length}"
            )
        );
    }

    #[rstest]
    fn test_decode_execution_report_wrong_template() {
        let mut data = encode_execution_report(
            "TEST",
            "test",
            1,
            None,
            OrderSide::Buy,
            SbeOrderType::Limit,
            SbeTif::Gtc,
            ExecutionType::New,
            OrderStatus::New,
            -2,
            -8,
            -8,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            "",
            false,
            false,
            0,
            0,
            None,
            expiry_reason::ExpiryReason::NullVal,
        );
        // Overwrite template_id to 50
        data[2..4].copy_from_slice(&50_u16.to_le_bytes());

        let err = decode_execution_report(&data).unwrap_err();
        assert!(err.to_string().contains("Wrong template ID"));
    }

    #[rstest]
    fn test_decode_account_position_single_balance() {
        let data = encode_account_position(
            1_709_654_400_000_000,                              // event_time_us
            1_709_654_400_000_000,                              // update_time_us
            &[("USDT", -8, 1_000_000_000_000, 50_000_000_000)], // free=10000.00000000, locked=500.00000000
        );

        let msg = decode_account_position(&data).unwrap();

        assert_eq!(msg.event_type, "outboundAccountPosition");
        assert_eq!(msg.event_time, 1_709_654_400_000);
        assert_eq!(msg.balances.len(), 1);
        assert_eq!(msg.balances[0].asset, "USDT");
        assert_eq!(
            msg.balances[0].free,
            Decimal::from_str_exact("10000.00000000").unwrap()
        );
        assert_eq!(
            msg.balances[0].locked,
            Decimal::from_str_exact("500.00000000").unwrap()
        );
    }

    #[rstest]
    fn test_decode_account_position_multiple_balances() {
        let data = encode_account_position(
            1_709_654_400_000_000,
            1_709_654_400_000_000,
            &[
                ("BTC", -8, 100_000_000, 0),        // free=1.00000000, locked=0.00000000
                ("USDT", -8, 5_000_000_000_000, 0), // free=50000.00000000, locked=0.00000000
            ],
        );

        let msg = decode_account_position(&data).unwrap();

        assert_eq!(msg.balances.len(), 2);
        assert_eq!(msg.balances[0].asset, "BTC");
        assert_eq!(
            msg.balances[0].free,
            Decimal::from_str_exact("1.00000000").unwrap()
        );
        assert_eq!(msg.balances[1].asset, "USDT");
        assert_eq!(
            msg.balances[1].free,
            Decimal::from_str_exact("50000.00000000").unwrap()
        );
    }

    #[rstest]
    fn test_decode_account_position_zero_balances() {
        let data = encode_account_position(1_709_654_400_000_000, 1_709_654_400_000_000, &[]);

        let msg = decode_account_position(&data).unwrap();
        assert!(msg.balances.is_empty());
    }

    #[rstest]
    #[case::above_limit_empty(crate::spot::sbe::MAX_GROUP_SIZE + 1, false)]
    #[case::above_limit_complete(crate::spot::sbe::MAX_GROUP_SIZE + 1, true)]
    #[case::max_count(u32::MAX, false)]
    fn test_decode_account_position_rejects_excessive_count(
        #[case] count: u32,
        #[case] complete: bool,
    ) {
        let entries = if complete {
            vec![("BTC", -2, 12345, 6789); count as usize]
        } else {
            Vec::new()
        };

        let mut data = encode_account_position(123_000, 456_000, &entries);
        let group_offset =
            HEADER_LEN + usize::from(outbound_account_position_event_codec::SBE_BLOCK_LENGTH);
        data[group_offset + 2..group_offset + group_size_encoding_codec::ENCODED_LENGTH]
            .copy_from_slice(&count.to_le_bytes());

        let err = decode_account_position(&data).unwrap_err();

        assert_eq!(
            err.downcast_ref::<crate::spot::sbe::SbeDecodeError>(),
            Some(&crate::spot::sbe::SbeDecodeError::GroupSizeTooLarge {
                count,
                max: crate::spot::sbe::MAX_GROUP_SIZE,
            })
        );
    }

    #[rstest]
    fn test_decode_account_position_accepts_maximum_count() {
        let entries = vec![("ASSET", -3, 12345, 6789); crate::spot::sbe::MAX_GROUP_SIZE as usize];
        let data = encode_account_position(123_000, 456_000, &entries);

        let msg = decode_account_position(&data).unwrap();

        assert_eq!(msg.event_type, "outboundAccountPosition");
        assert_eq!(msg.event_time, 123);
        assert_eq!(msg.last_update_time, 456);
        assert_eq!(msg.balances.len(), entries.len());

        for balance in msg.balances {
            assert_eq!(balance.asset, "ASSET");
            assert_eq!(balance.free, Decimal::new(12345, 3));
            assert_eq!(balance.locked, Decimal::new(6789, 3));
        }
    }

    #[rstest]
    fn test_decode_account_position_validates_all_assets_before_decoding() {
        let mut data = encode_account_position(
            123_000,
            456_000,
            &[("BTC", i8::MIN, 12345, 6789), ("USDT", -3, 4321, 8765)],
        );
        data.pop();

        let err = decode_account_position(&data).unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "Buffer too short for asset: expected {}, was {}",
                data.len() + 1,
                data.len()
            )
        );
    }

    #[rstest]
    fn test_decode_account_position_truncated_header() {
        let data = vec![0_u8; 5];
        let err = decode_account_position(&data).unwrap_err();
        assert!(err.to_string().contains("too short for SBE header"));
    }

    #[rstest]
    fn test_decode_account_position_wrong_template() {
        let mut data = encode_account_position(0, 0, &[]);
        data[2..4].copy_from_slice(&50_u16.to_le_bytes());

        let err = decode_account_position(&data).unwrap_err();
        assert!(err.to_string().contains("Wrong template ID"));
    }

    #[rstest]
    #[case::zero_v0(0, 0)]
    #[case::short_v0(0, ACCOUNT_POSITION_BLOCK_LENGTH_V0 as u16 - 1)]
    #[case::zero_v1(1, 0)]
    #[case::v0_width_in_v1(1, ACCOUNT_POSITION_BLOCK_LENGTH_V0 as u16)]
    #[case::short_v1(1, outbound_account_position_event_codec::SBE_BLOCK_LENGTH - 1)]
    #[case::short_current(5, outbound_account_position_event_codec::SBE_BLOCK_LENGTH - 1)]
    #[case::short_future(6, outbound_account_position_event_codec::SBE_BLOCK_LENGTH - 1)]
    fn test_decode_account_position_rejects_short_declared_block(
        #[case] version: u16,
        #[case] block_length: u16,
    ) {
        let mut data = encode_account_position(123_000, 456_000, &[("BTC", -2, 12345, 6789)]);
        data[..2].copy_from_slice(&block_length.to_le_bytes());
        data[6..8].copy_from_slice(&version.to_le_bytes());

        let min_block_len = if version == 0 {
            ACCOUNT_POSITION_BLOCK_LENGTH_V0
        } else {
            usize::from(outbound_account_position_event_codec::SBE_BLOCK_LENGTH)
        };

        let err = decode_account_position(&data).unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "SBE account position block length too short: expected at least {min_block_len}, was {block_length}"
            )
        );
    }

    #[rstest]
    fn test_decode_account_position_rejects_truncated_framing() {
        let data = encode_account_position(
            123_000,
            456_000,
            &[("BTC", -2, 12345, 6789), ("USDT", -3, 4321, 8765)],
        );

        for length in 0..data.len() {
            assert!(
                decode_account_position(&data[..length]).is_err(),
                "Accepted truncated account position of length {length}"
            );
        }
    }

    #[rstest]
    #[case::zero_empty(0, 0)]
    #[case::zero_nonempty(0, 1)]
    #[case::short_empty(ACCOUNT_POSITION_BALANCE_BLOCK_LENGTH as u16 - 1, 0)]
    #[case::short_nonempty(ACCOUNT_POSITION_BALANCE_BLOCK_LENGTH as u16 - 1, 1)]
    fn test_decode_account_position_rejects_short_entry_block(
        #[case] block_length: u16,
        #[case] count: u32,
    ) {
        let mut data = encode_account_position(123_000, 456_000, &[("BTC", -2, 12345, 6789)]);
        let group_offset =
            HEADER_LEN + usize::from(outbound_account_position_event_codec::SBE_BLOCK_LENGTH);
        data[group_offset..group_offset + 2].copy_from_slice(&block_length.to_le_bytes());
        data[group_offset + 2..group_offset + group_size_encoding_codec::ENCODED_LENGTH]
            .copy_from_slice(&count.to_le_bytes());

        let err = decode_account_position(&data).unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "SBE balances entry block length too short: expected at least {ACCOUNT_POSITION_BALANCE_BLOCK_LENGTH}, was {block_length}"
            )
        );
    }

    #[rstest]
    #[case::first(0)]
    #[case::second(1)]
    fn test_decode_account_position_rejects_oversized_asset(#[case] index: usize) {
        let mut data = encode_account_position(
            123_000,
            456_000,
            &[("BTC", -2, 12345, 6789), ("USDT", -3, 4321, 8765)],
        );
        let mut asset_offset = HEADER_LEN
            + usize::from(outbound_account_position_event_codec::SBE_BLOCK_LENGTH)
            + group_size_encoding_codec::ENCODED_LENGTH
            + ACCOUNT_POSITION_BALANCE_BLOCK_LENGTH;

        if index == 1 {
            asset_offset += 1 + "BTC".len() + ACCOUNT_POSITION_BALANCE_BLOCK_LENGTH;
        }

        data[asset_offset] = u8::MAX;

        let err = decode_account_position(&data).unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "Buffer too short for asset: expected {}, was {}",
                asset_offset + 1 + usize::from(u8::MAX),
                data.len()
            )
        );
    }

    #[rstest]
    #[case::v0(
        0,
        ACCOUNT_POSITION_BLOCK_LENGTH_V0,
        ACCOUNT_POSITION_BALANCE_BLOCK_LENGTH
    )]
    #[case::v1(
        1,
        usize::from(outbound_account_position_event_codec::SBE_BLOCK_LENGTH),
        ACCOUNT_POSITION_BALANCE_BLOCK_LENGTH
    )]
    #[case::current(
        5,
        usize::from(outbound_account_position_event_codec::SBE_BLOCK_LENGTH),
        ACCOUNT_POSITION_BALANCE_BLOCK_LENGTH
    )]
    #[case::fixed_extension(5, usize::from(outbound_account_position_event_codec::SBE_BLOCK_LENGTH) + 4, ACCOUNT_POSITION_BALANCE_BLOCK_LENGTH)]
    #[case::entry_extension(5, usize::from(outbound_account_position_event_codec::SBE_BLOCK_LENGTH), ACCOUNT_POSITION_BALANCE_BLOCK_LENGTH + 4)]
    #[case::v0_extensions(0, ACCOUNT_POSITION_BLOCK_LENGTH_V0 + 4, ACCOUNT_POSITION_BALANCE_BLOCK_LENGTH + 4)]
    #[case::future_extensions(6, usize::from(outbound_account_position_event_codec::SBE_BLOCK_LENGTH) + 4, ACCOUNT_POSITION_BALANCE_BLOCK_LENGTH + 4)]
    fn test_decode_account_position_accepts_versioned_blocks(
        #[case] version: u16,
        #[case] block_length: usize,
        #[case] entry_block_length: usize,
    ) {
        let balances = [("BTC", -2, 12345, 6789), ("USDT", -3, 4321, 8765)];
        let original = encode_account_position(123_000, 456_000, &balances);
        let group_offset =
            HEADER_LEN + usize::from(outbound_account_position_event_codec::SBE_BLOCK_LENGTH);
        let mut data = original[..HEADER_LEN + ACCOUNT_POSITION_BLOCK_LENGTH_V0].to_vec();
        data.resize(HEADER_LEN + block_length, 0xa5);
        data[..2].copy_from_slice(&(block_length as u16).to_le_bytes());
        data[6..8].copy_from_slice(&version.to_le_bytes());
        data.extend_from_slice(
            &original[group_offset..group_offset + group_size_encoding_codec::ENCODED_LENGTH],
        );
        data[HEADER_LEN + block_length..HEADER_LEN + block_length + 2]
            .copy_from_slice(&(entry_block_length as u16).to_le_bytes());
        let mut entry_offset = group_offset + group_size_encoding_codec::ENCODED_LENGTH;

        for (asset, _, _, _) in balances {
            data.extend_from_slice(
                &original[entry_offset..entry_offset + ACCOUNT_POSITION_BALANCE_BLOCK_LENGTH],
            );
            data.resize(
                data.len() + entry_block_length - ACCOUNT_POSITION_BALANCE_BLOCK_LENGTH,
                0xa5,
            );
            let asset_offset = entry_offset + ACCOUNT_POSITION_BALANCE_BLOCK_LENGTH;
            entry_offset = asset_offset + 1 + asset.len();
            data.extend_from_slice(&original[asset_offset..entry_offset]);
        }

        let msg = decode_account_position(&data).unwrap();

        assert_eq!(msg.event_type, "outboundAccountPosition");
        assert_eq!(msg.event_time, 123);
        assert_eq!(msg.last_update_time, 456);
        assert_eq!(msg.balances.len(), balances.len());

        for (balance, (asset, exponent, free, locked)) in msg.balances.iter().zip(balances) {
            assert_eq!(balance.asset, asset);
            assert_eq!(balance.free, Decimal::new(free, (-exponent) as u32));
            assert_eq!(balance.locked, Decimal::new(locked, (-exponent) as u32));
        }
    }

    fn encode_balance_update(
        event_time_us: i64,
        clear_time_us: i64,
        qty_exponent: i8,
        free_qty_delta: i64,
        asset: &str,
    ) -> Vec<u8> {
        let total = 8 + 27 + 1 + asset.len();
        let mut buf_vec = vec![0_u8; total];

        let buf = WriteBuf::new(buf_vec.as_mut_slice());
        let enc =
            balance_update_event_codec::BalanceUpdateEventEncoder::default().wrap(buf, HEADER_LEN);
        let mut header = enc.header(0);
        let mut enc = header.parent().unwrap();

        enc.event_time(event_time_us);
        enc.clear_time(clear_time_us);
        enc.qty_exponent(qty_exponent);
        enc.free_qty_delta(free_qty_delta);
        enc.subscription_id(0xffff); // null
        enc.asset(asset);

        buf_vec
    }

    #[rstest]
    fn test_decode_balance_update() {
        let data = encode_balance_update(
            1_709_654_400_000_000, // event_time_us
            1_709_654_400_000_000, // clear_time_us
            -8,
            10_000_000_000, // delta = 100.00000000
            "BTC",
        );

        let msg = decode_balance_update(&data).unwrap();

        assert_eq!(msg.event_type, "balanceUpdate");
        assert_eq!(msg.event_time, 1_709_654_400_000);
        assert_eq!(msg.asset, "BTC");
        assert_eq!(msg.delta, "100.00000000");
        assert_eq!(msg.clear_time, 1_709_654_400_000);
    }

    #[rstest]
    fn test_decode_balance_update_rejects_null_exponent(#[values(0, 1, -1)] mantissa: i64) {
        let data = encode_balance_update(123_000, 456_000, i8::MIN, mantissa, "ASSET");

        let err = decode_balance_update(&data).unwrap_err();

        assert_eq!(
            err.to_string(),
            "Invalid SBE decimal exponent: -128 is null"
        );
    }

    #[rstest]
    fn test_decode_balance_update_truncated_header() {
        let data = vec![0_u8; 5];
        let err = decode_balance_update(&data).unwrap_err();
        assert!(err.to_string().contains("too short for SBE header"));
    }

    #[rstest]
    fn test_decode_balance_update_wrong_template() {
        let mut data = encode_balance_update(0, 0, -8, 0, "BTC");
        data[2..4].copy_from_slice(&50_u16.to_le_bytes());

        let err = decode_balance_update(&data).unwrap_err();
        assert!(err.to_string().contains("Wrong template ID"));
    }

    #[rstest]
    #[case::zero_v0(0, 0)]
    #[case::short_v0(0, BALANCE_UPDATE_BLOCK_LENGTH_V0 as u16 - 1)]
    #[case::zero_v1(1, 0)]
    #[case::v0_width_in_v1(1, BALANCE_UPDATE_BLOCK_LENGTH_V0 as u16)]
    #[case::short_v1(1, balance_update_event_codec::SBE_BLOCK_LENGTH - 1)]
    #[case::short_current(5, balance_update_event_codec::SBE_BLOCK_LENGTH - 1)]
    #[case::short_future(6, balance_update_event_codec::SBE_BLOCK_LENGTH - 1)]
    fn test_decode_balance_update_rejects_short_declared_block(
        #[case] version: u16,
        #[case] block_length: u16,
    ) {
        let mut data = encode_balance_update(123_000, 456_000, -2, 12345, "BTC");
        data[..2].copy_from_slice(&block_length.to_le_bytes());
        data[6..8].copy_from_slice(&version.to_le_bytes());

        let min_block_len = if version == 0 {
            BALANCE_UPDATE_BLOCK_LENGTH_V0
        } else {
            usize::from(balance_update_event_codec::SBE_BLOCK_LENGTH)
        };

        let err = decode_balance_update(&data).unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "SBE balance update block length too short: expected at least {min_block_len}, was {block_length}"
            )
        );
    }

    #[rstest]
    fn test_decode_balance_update_rejects_truncated_framing() {
        let data = encode_balance_update(123_000, 456_000, -2, 12345, "BTC");
        for length in 0..data.len() {
            assert!(
                decode_balance_update(&data[..length]).is_err(),
                "Accepted length {length}"
            );
        }
    }

    #[rstest]
    fn test_decode_balance_update_rejects_oversized_asset() {
        let mut data = encode_balance_update(123_000, 456_000, -2, 12345, "BTC");
        let asset_offset = HEADER_LEN + usize::from(balance_update_event_codec::SBE_BLOCK_LENGTH);
        data[asset_offset] = u8::MAX;

        let err = decode_balance_update(&data).unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "Buffer too short for asset: expected {}, was {}",
                asset_offset + 1 + usize::from(u8::MAX),
                data.len()
            )
        );
    }

    #[rstest]
    #[case::v0(0, BALANCE_UPDATE_BLOCK_LENGTH_V0)]
    #[case::v1(1, usize::from(balance_update_event_codec::SBE_BLOCK_LENGTH))]
    #[case::current(5, usize::from(balance_update_event_codec::SBE_BLOCK_LENGTH))]
    #[case::v0_extension(0, BALANCE_UPDATE_BLOCK_LENGTH_V0 + 4)]
    #[case::current_extension(5, usize::from(balance_update_event_codec::SBE_BLOCK_LENGTH) + 4)]
    #[case::future_extension(6, usize::from(balance_update_event_codec::SBE_BLOCK_LENGTH) + 4)]
    fn test_decode_balance_update_accepts_versioned_blocks(
        #[case] version: u16,
        #[case] block_length: usize,
    ) {
        let original = encode_balance_update(123_000, 456_000, -2, 12345, "BTC");
        let asset_offset = HEADER_LEN + usize::from(balance_update_event_codec::SBE_BLOCK_LENGTH);
        let mut data = original[..HEADER_LEN + BALANCE_UPDATE_BLOCK_LENGTH_V0].to_vec();
        data.resize(HEADER_LEN + block_length, 0xa5);
        data[..2].copy_from_slice(&(block_length as u16).to_le_bytes());
        data[6..8].copy_from_slice(&version.to_le_bytes());
        data.extend_from_slice(&original[asset_offset..]);

        let msg = decode_balance_update(&data).unwrap();

        assert_eq!(msg.event_type, "balanceUpdate");
        assert_eq!(msg.event_time, 123);
        assert_eq!(msg.clear_time, 456);
        assert_eq!(msg.asset, "BTC");
        assert_eq!(msg.delta, "123.45");
    }

    #[rstest]
    fn test_us_to_ms() {
        assert_eq!(us_to_ms(1_709_654_400_000_000), 1_709_654_400_000);
        assert_eq!(us_to_ms(1_709_654_400_123_456), 1_709_654_400_123);
    }

    #[rstest]
    fn test_us_to_ms_preserves_negative_submillisecond_value() {
        assert_eq!(us_to_ms(-1), -1);
    }

    #[rstest]
    fn test_decode_captured_execution_report_new() {
        let data = crate::common::testing::load_fixture_bytes(
            "spot/user_data_sbe/mainnet/execution_report_event_1.sbe",
        );
        let report = decode_execution_report(&data).unwrap();

        assert_eq!(report.symbol, "BTCUSDT");
        assert_eq!(report.client_order_id, "O-20200101-000000-000-000-0");
        assert_eq!(report.execution_type, BinanceSpotExecutionType::New);
        assert_eq!(report.order_status, BinanceOrderStatus::New);
        assert_eq!(report.side, BinanceSide::Buy);
        assert_eq!(report.order_type, "LIMIT");
        assert_eq!(report.time_in_force, BinanceTimeInForce::Gtc);
        assert_eq!(report.order_id, 12_345_678);
        assert!(report.is_working);
        assert!(!report.is_maker);
        assert_eq!(report.trade_id, -1);
    }

    #[rstest]
    fn test_decode_captured_execution_report_canceled() {
        let data = crate::common::testing::load_fixture_bytes(
            "spot/user_data_sbe/mainnet/execution_report_event_2.sbe",
        );
        let report = decode_execution_report(&data).unwrap();

        assert_eq!(report.symbol, "BTCUSDT");
        assert_eq!(report.execution_type, BinanceSpotExecutionType::Canceled);
        assert_eq!(report.order_status, BinanceOrderStatus::Canceled);
        assert_eq!(report.order_id, 12_345_678);
        assert!(!report.is_working);
    }

    #[rstest]
    fn test_decode_captured_account_position() {
        let data = crate::common::testing::load_fixture_bytes(
            "spot/user_data_sbe/mainnet/outbound_account_position_event_1.sbe",
        );
        let msg = decode_account_position(&data).unwrap();

        assert_eq!(msg.event_type, "outboundAccountPosition");
        assert_eq!(msg.balances.len(), 3);
        assert_eq!(msg.balances[0].asset, "BTC");
        assert_eq!(
            msg.balances[0].free,
            Decimal::from_str_exact("1.00000000").unwrap()
        );
        assert_eq!(msg.balances[1].asset, "BNB");
        assert_eq!(msg.balances[2].asset, "USDT");
        assert_eq!(
            msg.balances[2].free,
            Decimal::from_str_exact("50000.00000000").unwrap()
        );
    }
}
