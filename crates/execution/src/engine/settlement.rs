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

use anyhow::Context;
use nautilus_common::cache::{Cache, PositionRef};
use nautilus_core::UnixNanos;
use nautilus_model::{
    data::InstrumentClose,
    enums::{InstrumentCloseType, OrderSide, PositionSide},
    identifiers::{AccountId, InstrumentId, PositionId, TradeId, Venue},
    instruments::InstrumentAny,
    position::{Position, PositionReplayEvent, split_commission_qty},
    reports::{FillReport, mass_status::OptionDelivery},
    types::{Money, Quantity},
};
use rust_decimal::Decimal;

/// Applies a venue-reported binary option settlement to the original positions in the account.
///
/// Returns the settlement terms and each newly closed position with its prior quantity.
/// An already flat account returns no positions.
///
/// # Errors
///
/// Returns an error if the report is invalid, cached exposure or fees disagree with the
/// settlement, or a position update fails.
pub fn settle_position_report(
    cache: &mut Cache,
    report: &FillReport,
) -> anyhow::Result<(InstrumentClose, Vec<(Position, Quantity)>)> {
    let settlement = account_settlement_from_fill(report)?;
    let positions = settle_account(cache, &settlement)?;
    Ok((settlement.close, positions))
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

    let settlement = AccountSettlement {
        account_id,
        close,
        signed_qty: delivery.signed_qty,
        receipt: None,
    };

    match settle_account(cache, &settlement) {
        Ok(positions) => positions,
        Err(e) => {
            log::warn!("Cannot settle {instrument_id}/{account_id}: {e}");
            Vec::new()
        }
    }
}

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
    settle_instrument_close_filtered(cache, close, |_| true)
}

pub(super) fn settle_instrument_close_filtered(
    cache: &mut Cache,
    close: InstrumentClose,
    mut should_settle: impl FnMut(AccountId) -> bool,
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

    let positions = cache
        .positions_open_refs(None, Some(&instrument_id), None, None, None)
        .iter()
        .filter(|position| should_settle(position.account_id))
        .map(|position| (position.id, position.quantity))
        .collect();

    Ok(settle_positions(cache, close, positions))
}

/// Returns whether any position in the account records a settlement for this option.
///
/// While the cache retains a settled position, late fills update orders only, even during partial recovery.
#[must_use]
pub fn option_is_settled(
    cache: &Cache,
    account_id: AccountId,
    instrument_id: InstrumentId,
) -> bool {
    let is_option_delivery = option_expiration(cache, instrument_id).is_some();
    if !is_option_delivery && position_settlement_expiration(cache, instrument_id).is_none() {
        return false;
    }

    cache
        .positions_closed_refs(None, Some(&instrument_id), None, Some(&account_id), None)
        .iter()
        .any(|position| match position.replay_events.last() {
            Some(PositionReplayEvent::Settled { .. }) => true,
            Some(PositionReplayEvent::InstrumentClosed(_)) => is_option_delivery,
            _ => false,
        })
}

/// Returns whether the account has no open positions for this instrument and the recorded
/// closes match the reported settlement terms and fees.
#[must_use]
pub fn position_settlement_applied(cache: &Cache, report: &FillReport) -> bool {
    if cache.has_positions_open(
        None,
        Some(&report.instrument_id),
        None,
        Some(&report.account_id),
        None,
    ) {
        return false;
    }

    let Ok(settlement) = account_settlement_from_fill(report) else {
        return false;
    };

    let Some(receipt) = settlement.receipt else {
        return false;
    };

    let Ok(positions) = settlement_positions(cache, &settlement) else {
        return false;
    };

    !positions.is_empty() && allocate_settlement_commissions(positions, receipt).is_ok()
}

/// Returns the expiration of a cached option that requires authoritative delivery evidence.
#[must_use]
pub fn option_expiration(cache: &Cache, instrument_id: InstrumentId) -> Option<UnixNanos> {
    if instrument_id.venue.as_str() == "DERIBIT"
        && let Some(InstrumentAny::CryptoOption(option)) = cache.instrument(&instrument_id)
    {
        return Some(option.expiration_ns);
    }

    None
}

/// Returns the expiry of a binary option that settles through account settlement receipts.
///
/// Zero indicates that the instrument has no known expiry.
#[must_use]
pub fn position_settlement_expiration(
    cache: &Cache,
    instrument_id: InstrumentId,
) -> Option<UnixNanos> {
    if supports_position_settlement(instrument_id.venue)
        && let Some(InstrumentAny::BinaryOption(option)) = cache.instrument(&instrument_id)
    {
        return Some(option.expiration_ns);
    }

    None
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

struct AccountSettlement {
    account_id: AccountId,
    close: InstrumentClose,
    signed_qty: Decimal,
    receipt: Option<SettlementReceipt>,
}

#[derive(Clone, Copy)]
struct SettlementReceipt {
    trade_id: TradeId,
    commission: Money,
    qty_precision: u8,
}

struct SettlementPosition<'a> {
    position: PositionRef<'a>,
    qty: Quantity,
    signed_qty: Decimal,
    commission: Option<Money>,
}

fn account_settlement_from_fill(report: &FillReport) -> anyhow::Result<AccountSettlement> {
    let instrument_id = report.instrument_id;
    let account_id = report.account_id;
    anyhow::ensure!(
        report.is_settlement
            && supports_position_settlement(instrument_id.venue)
            && report.order_side == OrderSide::Sell
            && !report.last_qty.is_zero()
            && (Decimal::ZERO..=Decimal::ONE).contains(&report.last_px.as_decimal()),
        "invalid native settlement {} for {instrument_id}/{account_id}",
        report.trade_id,
    );

    let close = InstrumentClose::new(
        instrument_id,
        report.last_px,
        InstrumentCloseType::ContractExpired,
        report.ts_event,
        report.ts_init,
    );

    Ok(AccountSettlement {
        account_id,
        close,
        signed_qty: report.last_qty.as_decimal(),
        receipt: Some(SettlementReceipt {
            trade_id: report.trade_id,
            commission: report.commission,
            qty_precision: report.last_qty.precision,
        }),
    })
}

fn supports_position_settlement(venue: Venue) -> bool {
    venue.as_str() == "HYPERLIQUID"
}

fn settle_account(
    cache: &mut Cache,
    settlement: &AccountSettlement,
) -> anyhow::Result<Vec<(Position, Quantity)>> {
    let close = settlement.close;
    let positions = settlement_positions(cache, settlement)?;
    if positions.is_empty() {
        return Ok(Vec::new());
    }

    let Some(receipt) = settlement.receipt else {
        let positions = positions
            .into_iter()
            .map(|leg| (leg.position.id, leg.qty))
            .collect();
        return Ok(settle_positions(cache, close, positions));
    };

    let pending = allocate_settlement_commissions(positions, receipt)?;
    let mut settled = Vec::with_capacity(pending.len());

    for (position, commission) in pending {
        let qty = position.quantity;
        let mut position = (*position).clone();
        position.apply_settlement(close, commission, receipt.trade_id)?;
        settled.push((position, qty));
    }

    for (position, _) in &settled {
        cache.update_position(position)?;
    }

    Ok(settled)
}

fn settlement_positions<'a>(
    cache: &'a Cache,
    settlement: &AccountSettlement,
) -> anyhow::Result<Vec<SettlementPosition<'a>>> {
    let instrument_id = settlement.close.instrument_id;
    let account_id = settlement.account_id;
    let ts_event = settlement.close.ts_event;
    let open = cache.positions_open_refs(None, Some(&instrument_id), None, Some(&account_id), None);
    let mut positions = match settlement.receipt {
        Some(receipt) => recorded_settlement_positions(cache, settlement, receipt)?,
        None => Vec::new(),
    };

    if open.is_empty() && positions.is_empty() {
        return Ok(positions);
    }

    anyhow::ensure!(
        settlement.receipt.is_none()
            || matches!(
                cache.instrument(&instrument_id),
                Some(InstrumentAny::BinaryOption(_))
            ),
        "missing binary option for settlement of {instrument_id}/{account_id}",
    );

    anyhow::ensure!(
        open.iter().all(|position| {
            position.ts_last <= ts_event
                && (settlement.receipt.is_none()
                    || (position.events.iter().all(|fill| fill.ts_event <= ts_event)
                        && position
                            .adjustments
                            .iter()
                            .all(|event| event.ts_event <= ts_event)))
        }),
        "position timestamps disagree with settlement for {instrument_id}/{account_id} at {ts_event}",
    );

    positions.extend(open.into_iter().map(|position| SettlementPosition {
        qty: position.quantity,
        signed_qty: position.signed_decimal_qty(),
        commission: None,
        position,
    }));

    let net_qty = positions
        .iter()
        .try_fold(Decimal::ZERO, |total, leg| {
            total.checked_add(leg.signed_qty)
        })
        .context("settlement net quantity exceeds bounds")?;

    anyhow::ensure!(
        net_qty == settlement.signed_qty,
        "cached exposure {net_qty} disagrees with settlement for {instrument_id}/{account_id}, qty {} at {ts_event}",
        settlement.signed_qty,
    );

    Ok(positions)
}

fn recorded_settlement_positions<'a>(
    cache: &'a Cache,
    settlement: &AccountSettlement,
    receipt: SettlementReceipt,
) -> anyhow::Result<Vec<SettlementPosition<'a>>> {
    let mut positions = Vec::new();

    for position in cache.positions_closed_refs(
        None,
        Some(&settlement.close.instrument_id),
        None,
        Some(&settlement.account_id),
        None,
    ) {
        let Some(PositionReplayEvent::Settled {
            close,
            side,
            qty,
            commission,
            trade_id,
        }) = position.replay_events.last()
        else {
            continue;
        };

        anyhow::ensure!(
            *trade_id == receipt.trade_id
                && close.ts_event == settlement.close.ts_event
                && close.close_price == settlement.close.close_price,
            "native settlement {} conflicts with the recorded close for {}",
            receipt.trade_id,
            position.id,
        );

        let signed_qty = match side {
            PositionSide::Long => qty.as_decimal(),
            PositionSide::Short => -qty.as_decimal(),
            PositionSide::Flat => anyhow::bail!("flat position has a native close"),
        };

        positions.push(SettlementPosition {
            qty: *qty,
            signed_qty,
            commission: Some(*commission),
            position,
        });
    }

    Ok(positions)
}

fn allocate_settlement_commissions(
    mut positions: Vec<SettlementPosition<'_>>,
    receipt: SettlementReceipt,
) -> anyhow::Result<Vec<(PositionRef<'_>, Money)>> {
    let gross_qty = positions
        .iter()
        .try_fold(Quantity::zero(receipt.qty_precision), |total, leg| {
            total.checked_add(leg.qty)
        })
        .context("settlement gross quantity exceeds bounds")?;

    positions.sort_unstable_by_key(|leg| leg.position.id);
    let mut remaining_qty = gross_qty;
    let mut remaining_commission = receipt.commission;
    let mut pending = Vec::new();

    for leg in positions {
        let qty = leg.qty;
        let (commission, unallocated) = if qty == remaining_qty {
            (
                remaining_commission,
                Money::zero(receipt.commission.currency),
            )
        } else {
            split_commission_qty(remaining_commission, qty, remaining_qty)?
        };

        remaining_qty = remaining_qty
            .checked_sub(qty)
            .context("settlement qty underflow")?;
        remaining_commission = unallocated;

        if let Some(recorded) = leg.commission {
            // Delisted instruments can resolve to a different quote currency on zero-fee redelivery
            anyhow::ensure!(
                recorded == commission || (recorded.is_zero() && receipt.commission.is_zero()),
                "recorded fee disagrees with native settlement for {}",
                leg.position.id
            );
            continue;
        }

        pending.push((leg.position, commission));
    }

    Ok(pending)
}

fn settle_positions(
    cache: &mut Cache,
    close: InstrumentClose,
    positions: Vec<(PositionId, Quantity)>,
) -> Vec<(Position, Quantity)> {
    let mut settled = Vec::with_capacity(positions.len());

    for (position_id, last_qty) in positions {
        match cache.update_position_from_instrument_close(position_id, close) {
            Ok(position) => settled.push((position, last_qty)),
            Err(e) => log::error!("Cannot settle position {position_id}: {e}"),
        }
    }

    settled
}
