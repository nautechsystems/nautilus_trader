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

//! Position settlement from authoritative contract-expiration closes.
//!
//! The [`ExecutionEngine`](super::ExecutionEngine) applies these rules to closes it receives, and
//! event-store cache replay applies the same rules to captured closes.

use nautilus_common::cache::Cache;
use nautilus_core::UnixNanos;
use nautilus_model::{
    data::InstrumentClose,
    enums::InstrumentCloseType,
    identifiers::{AccountId, InstrumentId, PositionId},
    instruments::InstrumentAny,
    position::Position,
    reports::mass_status::OptionDelivery,
    types::Quantity,
};
use rust_decimal::Decimal;

/// Settles every open position in the binary option named by a contract-expiration `close`.
///
/// The first contract-expiration close cached for the instrument is authoritative. A later close
/// settles any position still open on the cached terms, and a conflicting price is logged. Returns
/// a transient copy of each settled position, without stored history, with the quantity the
/// settlement closed. The list is empty when `close` is not a contract expiration for a cached
/// binary option. A position that cannot be settled is logged and skipped.
///
/// # Errors
///
/// Returns an error if caching the close fails.
pub fn settle_instrument_close(
    cache: &mut Cache,
    close: InstrumentClose,
) -> anyhow::Result<Vec<(Position, Quantity)>> {
    let instrument_id = close.instrument_id;

    if close.close_type != InstrumentCloseType::ContractExpired
        || !matches!(
            cache.instrument(&instrument_id),
            Some(InstrumentAny::BinaryOption(_))
        )
    {
        return Ok(Vec::new());
    }

    let close = if let Some(settled) = settlement_close(cache, &instrument_id) {
        if settled.close_price != close.close_price {
            log::error!(
                "Ignoring conflicting instrument close for {instrument_id}: settled at {}, received {}",
                settled.close_price,
                close.close_price,
            );
        }

        settled
    } else {
        cache.add_instrument_close(close)?;
        close
    };

    Ok(settle_positions(cache, None, close))
}

/// Returns the expiration of a Deribit option, which requires authoritative delivery evidence.
#[must_use]
pub fn option_expiration(cache: &Cache, instrument_id: InstrumentId) -> Option<UnixNanos> {
    if instrument_id.venue.as_str() == "DERIBIT"
        && let Some(InstrumentAny::CryptoOption(option)) = cache.instrument(&instrument_id)
    {
        return Some(option.expiration_ns);
    }

    None
}

pub(super) fn settle_option_delivery(
    cache: &mut Cache,
    account_id: AccountId,
    delivery: &OptionDelivery,
) -> Vec<(Position, Quantity)> {
    let close = delivery.close;
    let instrument_id = close.instrument_id;
    if close.close_type != InstrumentCloseType::ContractExpired
        || close.close_price.as_decimal() < Decimal::ZERO
        || option_expiration(cache, instrument_id) != Some(close.ts_event)
    {
        return Vec::new();
    }

    let open = cache.positions_open_refs(None, Some(&instrument_id), None, Some(&account_id), None);
    if open.is_empty() {
        return Vec::new();
    }

    let signed_qty = open.iter().try_fold(Decimal::ZERO, |total, position| {
        total.checked_add(position.signed_decimal_qty())
    });

    if signed_qty != Some(delivery.signed_qty)
        || open
            .iter()
            .any(|position| position.ts_last > close.ts_event)
    {
        log::warn!(
            "Cannot settle {instrument_id}/{account_id}: cached exposure {signed_qty:?} or position timestamp disagrees with delivery qty {} at {}",
            delivery.signed_qty,
            close.ts_event
        );
        return Vec::new();
    }

    drop(open);

    settle_positions(cache, Some(account_id), close)
}

/// Returns whether delivery already settled exposure in the account for this option.
#[must_use]
pub fn option_is_settled(
    cache: &Cache,
    account_id: AccountId,
    instrument_id: InstrumentId,
) -> bool {
    option_expiration(cache, instrument_id).is_some()
        && cache
            .positions_closed_refs(None, Some(&instrument_id), None, Some(&account_id), None)
            .iter()
            .any(|position| position.is_settled())
}

fn settle_positions(
    cache: &mut Cache,
    account_id: Option<AccountId>,
    close: InstrumentClose,
) -> Vec<(Position, Quantity)> {
    let positions: Vec<(PositionId, Quantity)> = cache
        .positions_open_refs(
            None,
            Some(&close.instrument_id),
            None,
            account_id.as_ref(),
            None,
        )
        .iter()
        .map(|position| (position.id, position.quantity))
        .collect();
    let mut settled = Vec::with_capacity(positions.len());

    for (position_id, last_qty) in positions {
        match cache.update_position_from_instrument_close(position_id, close) {
            Ok(position) => settled.push((position, last_qty)),
            Err(e) => log::error!("Cannot settle position {position_id}: {e}"),
        }
    }

    settled
}

/// Returns the contract-expiration close that settled binary option `instrument_id`, if any.
#[must_use]
pub fn settlement_close(cache: &Cache, instrument_id: &InstrumentId) -> Option<InstrumentClose> {
    if !matches!(
        cache.instrument(instrument_id),
        Some(InstrumentAny::BinaryOption(_))
    ) {
        return None;
    }

    cache
        .instrument_close(instrument_id)
        .copied()
        .filter(|close| close.close_type == InstrumentCloseType::ContractExpired)
}
