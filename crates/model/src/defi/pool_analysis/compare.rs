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

//! Pool profiler state comparison utilities.

use super::{position::PoolPosition, profiler::PoolProfiler};
use crate::defi::pool_analysis::snapshot::PoolSnapshot;

/// Result of comparing a replayed pool profiler against an on-chain snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolProfilerComparison {
    /// All compared fields match.
    Match,
    /// The sqrt price differs.
    SqrtPriceMismatch,
    /// The fee protocol differs.
    FeeProtocolMismatch,
    /// The accrued protocol-fee balances differ.
    ProtocolFeesMismatch,
    /// One or more structural fields differ.
    Mismatch,
    /// Fee growth or position tokens owed differ.
    FeeAccountingMismatch,
}

impl PoolProfilerComparison {
    /// Returns `true` when every compared field matches.
    #[must_use]
    pub const fn is_exact_match(self) -> bool {
        matches!(self, Self::Match)
    }

    /// Returns `true` when the snapshot can seed the profiler cache.
    #[must_use]
    pub const fn is_valid_for_snapshot(self) -> bool {
        matches!(
            self,
            Self::Match
                | Self::SqrtPriceMismatch
                | Self::FeeProtocolMismatch
                | Self::ProtocolFeesMismatch
                | Self::FeeAccountingMismatch
        )
    }
}

/// Returns whether all compared pool, tick, and position fields match.
///
/// Logs matching checks at info level, structural mismatches as errors, and non-structural
/// classifications as warnings. Individual fee accounting differences appear in debug logs.
///
/// # Panics
///
/// Panics if the profiler has not been initialized.
#[must_use]
pub fn compare_pool_profiler(profiler: &PoolProfiler, snapshot: &PoolSnapshot) -> bool {
    compare_pool_profiler_detailed(profiler, snapshot).is_exact_match()
}

/// Compares a pool profiler's internal state with on-chain state and classifies mismatches.
///
/// Structural mismatches take priority, followed by sqrt price, fee protocol, accrued protocol-fee
/// balances, and fee accounting. Returns [`PoolProfilerComparison::Match`] when all compared fields
/// agree.
///
/// Snapshot validity requires matching current tick, active liquidity, and the presence and
/// liquidity of supplied ticks and positions. All other differences are non-blocking.
///
/// The RPC snapshot can include pool updates after the last replayed event in the block.
/// Fee differences can also arise from missing `SetFeeProtocol` events or differences in
/// per-step fee rounding.
///
/// # Panics
///
/// Panics if the profiler has not been initialized.
#[must_use]
pub fn compare_pool_profiler_detailed(
    profiler: &PoolProfiler,
    snapshot: &PoolSnapshot,
) -> PoolProfilerComparison {
    assert!(profiler.is_initialized, "Profiler is not initialized");

    let comparison = compare_pool_state(profiler, snapshot);
    let (ticks_match, tick_fees_match) = compare_ticks(profiler, snapshot);
    let (positions_match, position_fees_match) = compare_positions(profiler, snapshot);
    if !ticks_match || !positions_match {
        return PoolProfilerComparison::Mismatch;
    }

    let comparison = match comparison {
        PoolProfilerComparison::Match if !tick_fees_match || !position_fees_match => {
            PoolProfilerComparison::FeeAccountingMismatch
        }
        comparison => comparison,
    };

    match comparison {
        PoolProfilerComparison::SqrtPriceMismatch => {
            log::warn!("Pool profiler sqrt ratio differs, but all structural state matches");
        }
        PoolProfilerComparison::FeeProtocolMismatch => {
            log::warn!("Pool profiler fee protocol differs, but all structural state matches");
        }
        PoolProfilerComparison::ProtocolFeesMismatch => {
            log::warn!("Pool profiler protocol fees differ, but all structural state matches");
        }
        PoolProfilerComparison::FeeAccountingMismatch => {
            log::warn!("Pool profiler fee accounting differs, but all structural state matches");
        }
        PoolProfilerComparison::Match | PoolProfilerComparison::Mismatch => {}
    }

    comparison
}

fn compare_pool_state(profiler: &PoolProfiler, snapshot: &PoolSnapshot) -> PoolProfilerComparison {
    let mut structural_match = true;
    let mut sqrt_price_matches = true;

    if snapshot.state.current_tick == profiler.state.current_tick {
        log::info!("✓ current_tick matches: {}", snapshot.state.current_tick);
    } else {
        log::error!(
            "Tick mismatch: profiler={}, compared={}",
            profiler.state.current_tick,
            snapshot.state.current_tick
        );
        structural_match = false;
    }

    if snapshot.state.price_sqrt_ratio_x96 == profiler.state.price_sqrt_ratio_x96 {
        log::info!(
            "✓ sqrt_price_x96 matches: {}",
            profiler.state.price_sqrt_ratio_x96,
        );
    } else {
        log::warn!(
            "Sqrt ratio mismatch: profiler={}, compared={}",
            profiler.state.price_sqrt_ratio_x96,
            snapshot.state.price_sqrt_ratio_x96
        );
        sqrt_price_matches = false;
    }

    let fee_protocol_matches = compare_fee_protocol(profiler, snapshot);

    let protocol_fees_match = compare_protocol_fees(profiler, snapshot);

    if snapshot.state.liquidity == profiler.tick_map.liquidity {
        log::info!("✓ liquidity matches: {}", snapshot.state.liquidity);
    } else {
        log::error!(
            "Liquidity mismatch: profiler={}, compared={}",
            profiler.tick_map.liquidity,
            snapshot.state.liquidity
        );
        structural_match = false;
    }

    let fee_growth = (
        profiler.state.fee_growth_global_0,
        profiler.state.fee_growth_global_1,
    );

    let snapshot_fee_growth = (
        snapshot.state.fee_growth_global_0,
        snapshot.state.fee_growth_global_1,
    );

    let fee_growth_matches = fee_growth == snapshot_fee_growth;
    if !fee_growth_matches {
        log::debug!(
            "Global fee growth differs: profiler=(token0={}, token1={}), compared=(token0={}, token1={})",
            fee_growth.0,
            fee_growth.1,
            snapshot_fee_growth.0,
            snapshot_fee_growth.1,
        );
    }

    if !structural_match {
        PoolProfilerComparison::Mismatch
    } else if !sqrt_price_matches {
        PoolProfilerComparison::SqrtPriceMismatch
    } else if !fee_protocol_matches {
        PoolProfilerComparison::FeeProtocolMismatch
    } else if !protocol_fees_match {
        PoolProfilerComparison::ProtocolFeesMismatch
    } else if !fee_growth_matches {
        PoolProfilerComparison::FeeAccountingMismatch
    } else {
        PoolProfilerComparison::Match
    }
}

fn compare_fee_protocol(profiler: &PoolProfiler, snapshot: &PoolSnapshot) -> bool {
    if snapshot.state.fee_protocol == profiler.state.fee_protocol
        && snapshot.state.fee_protocol0_basis_points == profiler.state.fee_protocol0_basis_points
        && snapshot.state.fee_protocol1_basis_points == profiler.state.fee_protocol1_basis_points
    {
        log::info!(
            "✓ fee_protocol matches: packed={}, token0_bps={:?}, token1_bps={:?}",
            snapshot.state.fee_protocol,
            snapshot.state.fee_protocol0_basis_points,
            snapshot.state.fee_protocol1_basis_points,
        );
        true
    } else {
        log::warn!(
            "Fee protocol mismatch: profiler=(packed={}, token0_bps={:?}, token1_bps={:?}), compared=(packed={}, token0_bps={:?}, token1_bps={:?})",
            profiler.state.fee_protocol,
            profiler.state.fee_protocol0_basis_points,
            profiler.state.fee_protocol1_basis_points,
            snapshot.state.fee_protocol,
            snapshot.state.fee_protocol0_basis_points,
            snapshot.state.fee_protocol1_basis_points,
        );
        false
    }
}

fn compare_protocol_fees(profiler: &PoolProfiler, snapshot: &PoolSnapshot) -> bool {
    if snapshot.state.protocol_fees_token0 == profiler.state.protocol_fees_token0
        && snapshot.state.protocol_fees_token1 == profiler.state.protocol_fees_token1
    {
        log::info!(
            "✓ protocol_fees match: token0={}, token1={}",
            snapshot.state.protocol_fees_token0,
            snapshot.state.protocol_fees_token1
        );
        true
    } else {
        log::warn!(
            "Protocol fees mismatch: profiler=(token0={}, token1={}), compared=(token0={}, token1={})",
            profiler.state.protocol_fees_token0,
            profiler.state.protocol_fees_token1,
            snapshot.state.protocol_fees_token0,
            snapshot.state.protocol_fees_token1
        );
        false
    }
}

fn compare_ticks(profiler: &PoolProfiler, snapshot: &PoolSnapshot) -> (bool, bool) {
    let total_ticks = snapshot.ticks.len();
    let mut ticks_match = true;
    let mut tick_fees_match = true;
    let mut tick_mismatches = 0;

    for tick in &snapshot.ticks {
        let Some(profiler_tick) = profiler.get_tick(tick.value) else {
            log::error!(
                "Tick {} not found in the profiler but provided in the compare mapping",
                tick.value
            );
            ticks_match = false;
            continue;
        };

        let mut all_tick_fields_matching = true;

        if profiler_tick.liquidity_net != tick.liquidity_net {
            log::error!(
                "Tick {} mismatch on net liquidity: profiler={}, compared={}",
                tick.value,
                profiler_tick.liquidity_net,
                tick.liquidity_net
            );
            all_tick_fields_matching = false;
        }

        if profiler_tick.liquidity_gross != tick.liquidity_gross {
            log::error!(
                "Tick {} mismatch on gross liquidity: profiler={}, compared={}",
                tick.value,
                profiler_tick.liquidity_gross,
                tick.liquidity_gross
            );
            all_tick_fields_matching = false;
        }

        let fee_growth_outside = (
            profiler_tick.fee_growth_outside_0,
            profiler_tick.fee_growth_outside_1,
        );

        let snapshot_fee_growth_outside = (tick.fee_growth_outside_0, tick.fee_growth_outside_1);
        if fee_growth_outside != snapshot_fee_growth_outside {
            log::debug!(
                "Tick {} fee growth outside differs: profiler=(token0={}, token1={}), compared=(token0={}, token1={})",
                tick.value,
                fee_growth_outside.0,
                fee_growth_outside.1,
                snapshot_fee_growth_outside.0,
                snapshot_fee_growth_outside.1,
            );
            tick_fees_match = false;
        }

        if !all_tick_fields_matching {
            tick_mismatches += 1;
            ticks_match = false;
        }
    }

    if tick_mismatches == 0 {
        log::info!("✓ Provided {total_ticks} ticks with liquidity net and gross are matching");
    }

    (ticks_match, tick_fees_match)
}

fn compare_positions(profiler: &PoolProfiler, snapshot: &PoolSnapshot) -> (bool, bool) {
    let total_positions = snapshot.positions.len();
    let mut positions_match = true;
    let mut position_fees_match = true;
    let mut position_mismatches = 0;

    for position in &snapshot.positions {
        let Some(profiler_position) =
            profiler.get_position(&position.owner, position.tick_lower, position.tick_upper)
        else {
            log::error!(
                "Position {} not found in the profiler but provided in the compare mapping",
                position.owner
            );
            positions_match = false;
            continue;
        };

        let position_key = PoolPosition::get_position_key(
            &position.owner,
            position.tick_lower,
            position.tick_upper,
        );

        if position.liquidity != profiler_position.liquidity {
            log::error!(
                "Position '{}' mismatch on liquidity: profiler={}, compared={}",
                position_key,
                profiler_position.liquidity,
                position.liquidity
            );
            position_mismatches += 1;
        }

        let fees = (
            profiler_position.fee_growth_inside_0_last,
            profiler_position.fee_growth_inside_1_last,
            profiler_position.tokens_owed_0,
            profiler_position.tokens_owed_1,
        );

        let snapshot_fees = (
            position.fee_growth_inside_0_last,
            position.fee_growth_inside_1_last,
            position.tokens_owed_0,
            position.tokens_owed_1,
        );

        if fees != snapshot_fees {
            log::debug!(
                "Position '{position_key}' fee accounting differs: profiler=(inside0_last={}, inside1_last={}, owed0={}, owed1={}), compared=(inside0_last={}, inside1_last={}, owed0={}, owed1={})",
                fees.0,
                fees.1,
                fees.2,
                fees.3,
                snapshot_fees.0,
                snapshot_fees.1,
                snapshot_fees.2,
                snapshot_fees.3,
            );
            position_fees_match = false;
        }
    }

    if position_mismatches == 0 {
        log::info!("✓ Provided {total_positions} active positions with liquidity are matching");
    } else {
        positions_match = false;
    }

    (positions_match, position_fees_match)
}
