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

//! Pool profiling utilities for analyzing DeFi pool event data.

use std::sync::Arc;

use ahash::AHashMap;
use alloy_primitives::{Address, I256, U160, U256};
use nautilus_core::UnixNanos;

use crate::defi::{
    DexType, PoolLiquidityUpdate, PoolSwap, SharedPool,
    data::{
        DexPoolData, PoolFeeCollect, PoolFeeProtocolCollect, PoolFeeProtocolUpdate,
        PoolLiquidityUpdateType, block::BlockPosition, flash::PoolFlash,
    },
    pool_analysis::{
        error::{
            PoolEventKind, PoolEventLocation, PoolProfilerError, liquidity_error_with_location,
        },
        position::PoolPosition,
        quote::SwapQuote,
        size_estimator,
        snapshot::{PROTOCOL_FEE_BASIS_POINTS_DENOMINATOR, PoolAnalytics, PoolSnapshot, PoolState},
        swap_math::{SwapStepResult, compute_swap_step},
    },
    reporting::{BlockchainSyncReportItems, BlockchainSyncReporter},
    tick_map::{
        TickMap,
        full_math::{FullMath, Q128},
        liquidity_math::{liquidity_math_add, try_liquidity_math_add},
        sqrt_price_math::{get_amount0_delta, get_amount1_delta, get_amounts_for_liquidity},
        tick::{CrossedTick, PoolTick},
        tick_math::{
            MAX_SQRT_RATIO, MIN_SQRT_RATIO, get_sqrt_ratio_at_tick, get_tick_at_sqrt_ratio,
        },
    },
};

/// A DeFi pool state tracker and event processor for UniswapV3-style AMM pools.
///
/// The `PoolProfiler` provides complete pool state management including:
/// - Liquidity position tracking and management.
/// - Tick crossing and price movement simulation.
/// - Fee accumulation and distribution tracking.
/// - Protocol fee calculation.
/// - Pool state validation and maintenance.
///
/// This profiler can both process historical events and execute new operations,
/// making it suitable for both backtesting and simulation scenarios.
///
/// # Usage
///
/// Create a new profiler with a pool definition, initialize it with a starting price,
/// then either process historical events or execute new pool operations to simulate
/// trading activity and analyze pool behavior.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.model", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.model")
)]
pub struct PoolProfiler {
    /// Pool definition.
    pub pool: SharedPool,
    /// Position tracking by position key (`owner:tick_lower:tick_upper`).
    positions: AHashMap<String, PoolPosition>,
    /// Tick map managing liquidity distribution across price ranges.
    pub tick_map: TickMap,
    /// Global pool state including current price, tick, and cumulative flows with fees.
    pub state: PoolState,
    /// Analytics counters tracking pool operations and performance metrics.
    pub analytics: PoolAnalytics,
    /// The block position of the last processed event.
    pub last_processed_event: Option<BlockPosition>,
    /// The event timestamp of the last processed event.
    pub last_processed_ts: Option<UnixNanos>,
    /// Flag indicating whether the pool has been initialized with a starting price.
    pub is_initialized: bool,
    /// Optional progress reporter for tracking event processing.
    reporter: Option<BlockchainSyncReporter>,
    /// The last block number that was reported (used for progress tracking).
    last_reported_block: u64,
}

impl PoolProfiler {
    /// Creates a new [`PoolProfiler`] instance for tracking pool state and events.
    ///
    /// # Panics
    ///
    /// Panics if the pool's tick spacing is not set.
    #[must_use]
    pub fn new(pool: SharedPool) -> Self {
        let tick_spacing = pool.tick_spacing.expect("Pool tick spacing must be set");
        let mut state = PoolState::default();
        if let Some((fee_protocol0, fee_protocol1)) =
            initial_protocol_fee_basis_points(pool.dex.name, pool.fee)
        {
            state.set_protocol_fee_basis_points(fee_protocol0, fee_protocol1);
        }

        Self {
            pool,
            positions: AHashMap::new(),
            tick_map: TickMap::new(tick_spacing),
            state,
            analytics: PoolAnalytics::default(),
            last_processed_event: None,
            last_processed_ts: None,
            is_initialized: false,
            reporter: None,
            last_reported_block: 0,
        }
    }

    /// Initializes the pool with a starting price and activates the profiler.
    ///
    /// # Errors
    ///
    /// Returns an error if the profiler has already been initialized, or if the pool config carries
    /// an `initial_tick` that disagrees with the tick derived from `price_sqrt_ratio_x96`.
    pub fn initialize(&mut self, price_sqrt_ratio_x96: U160) -> Result<(), PoolProfilerError> {
        if self.is_initialized {
            return Err(PoolProfilerError::AlreadyInitialized {
                instrument_id: self.pool.instrument_id,
                pool_identifier: self.pool.pool_identifier,
            });
        }

        let calculated_tick = get_tick_at_sqrt_ratio(price_sqrt_ratio_x96);

        if let Some(initial_tick) = self.pool.initial_tick
            && initial_tick != calculated_tick
        {
            return Err(PoolProfilerError::InitialTickMismatch {
                instrument_id: self.pool.instrument_id,
                pool_identifier: self.pool.pool_identifier,
                initial_tick,
                calculated_tick,
            });
        }

        log::info!(
            "Initializing pool profiler with tick {calculated_tick} and price sqrt ratio {price_sqrt_ratio_x96}"
        );

        self.state.current_tick = calculated_tick;
        self.state.price_sqrt_ratio_x96 = price_sqrt_ratio_x96;
        self.is_initialized = true;
        Ok(())
    }

    /// Returns an error if the pool has not been initialized.
    ///
    /// # Errors
    ///
    /// Returns an error if [`Self::initialize`] or [`Self::restore_from_snapshot`] has not been
    /// called yet.
    pub fn check_if_initialized(&self, event_kind: PoolEventKind) -> Result<(), PoolProfilerError> {
        if !self.is_initialized {
            return Err(PoolProfilerError::NotInitialized {
                instrument_id: self.pool.instrument_id,
                pool_identifier: self.pool.pool_identifier,
                event_kind,
            });
        }

        Ok(())
    }

    fn event_location(
        &self,
        event_kind: PoolEventKind,
        block: u64,
        transaction_index: u32,
        log_index: u32,
    ) -> PoolEventLocation {
        PoolEventLocation {
            instrument_id: self.pool.instrument_id,
            pool_identifier: self.pool.pool_identifier,
            block,
            transaction_index,
            log_index,
            event_kind,
        }
    }

    /// Processes a historical pool event and updates internal state.
    ///
    /// Handles all types of pool events (swaps, mints, burns, fee collections),
    /// and updates the profiler's internal state accordingly. This is the main
    /// entry point for processing historical blockchain events.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Pool is not initialized.
    /// - Event contains invalid data (tick ranges, amounts).
    /// - Mathematical operations overflow.
    /// - Swap replay cannot maintain the initialized tick partition.
    pub fn process(&mut self, event: &DexPoolData) -> anyhow::Result<()> {
        if self.check_if_already_processed(
            event.block_number(),
            event.transaction_index(),
            event.log_index(),
        ) {
            return Ok(());
        }

        match event {
            DexPoolData::Swap(swap) => self.process_swap(swap)?,
            DexPoolData::LiquidityUpdate(update) => match update.kind {
                PoolLiquidityUpdateType::Mint => self.process_mint(update)?,
                PoolLiquidityUpdateType::Burn => self.process_burn(update)?,
            },
            DexPoolData::FeeCollect(collect) => self.process_collect(collect)?,
            DexPoolData::FeeProtocolUpdate(update) => self.process_fee_protocol_update(update)?,
            DexPoolData::FeeProtocolCollect(collect) => {
                self.process_fee_protocol_collect(collect)?;
            }
            DexPoolData::Flash(flash) => self.process_flash(flash)?,
        }

        self.update_reporter_if_enabled(event.block_number());

        Ok(())
    }

    // Checks if we need to skip events at or before the last processed event to prevent double-processing.
    fn check_if_already_processed(&self, block: u64, tx_idx: u32, log_idx: u32) -> bool {
        if let Some(last_event) = &self.last_processed_event {
            let should_skip = block < last_event.number
                || (block == last_event.number && tx_idx < last_event.transaction_index)
                || (block == last_event.number
                    && tx_idx == last_event.transaction_index
                    && log_idx <= last_event.log_index);

            if should_skip {
                log::debug!(
                    "Skipping already processed event at block {block} tx {tx_idx} log {log_idx}"
                );
            }

            return should_skip;
        }

        false
    }

    /// Auto-updates reporter if it's enabled.
    fn update_reporter_if_enabled(&mut self, current_block: u64) {
        // Auto-update reporter if enabled
        if let Some(reporter) = &mut self.reporter {
            let blocks_processed = current_block.saturating_sub(self.last_reported_block);
            if blocks_processed > 0 {
                reporter.update(blocks_processed as usize);
                self.last_reported_block = current_block;
                if reporter.should_log_progress(current_block, current_block) {
                    reporter.log_progress(current_block);
                }
            }
        }
    }

    /// Processes a historical swap event from blockchain data.
    ///
    /// Replays the swap by simulating it through [`Self::simulate_swap_through_ticks`],
    /// then verifies the simulation results against the actual event data. Tick and
    /// liquidity mismatches are corrected only when no simulated crossings occurred
    /// and anchoring to the event tick preserves the initialized tick partition.
    /// Otherwise, replay returns an error without changing the profiler. The event price
    /// serves as the simulation limit, so wrong-side or out-of-bounds event prices also
    /// return an error without changing the profiler. After a successful simulation, sqrt
    /// price mismatches are corrected to match the event.
    ///
    /// # Use Case
    ///
    /// Historical event processing when rebuilding pool state from blockchain events.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Pool initialization checks fail.
    /// - Swap simulation fails (see [`Self::simulate_swap_through_ticks`] errors).
    /// - A structural mismatch involves simulated crossings or anchoring across an initialized
    ///   tick.
    pub fn process_swap(&mut self, swap: &PoolSwap) -> anyhow::Result<()> {
        self.check_if_initialized(PoolEventKind::Swap)?;

        if self.check_if_already_processed(swap.block, swap.transaction_index, swap.log_index) {
            return Ok(());
        }

        let zero_for_one = if swap.amount0.is_zero() && swap.amount1.is_zero() {
            swap.sqrt_price_x96 < self.state.price_sqrt_ratio_x96
        } else {
            swap.amount0.is_positive()
        };

        let amount_specified = if zero_for_one {
            swap.amount0
        } else {
            swap.amount1
        };

        // For price limit use the final sqrt price from swap, which is a
        // good proxy to price limit
        let sqrt_price_limit_x96 = swap.sqrt_price_x96;
        let location = self.event_location(
            PoolEventKind::Swap,
            swap.block,
            swap.transaction_index,
            swap.log_index,
        );
        let swap_quote = self
            .simulate_swap_through_ticks(amount_specified, zero_for_one, sqrt_price_limit_x96, true)
            .map_err(|e| Self::wrap_liquidity_error(e, location.clone()))?;

        self.validate_swap_replay(swap, &swap_quote, location)?;
        self.apply_swap_event(swap, &swap_quote);
        Ok(())
    }

    /// Executes a new simulated swap and returns the resulting event.
    ///
    /// This is the public API for forward simulation of swap operations. It delegates
    /// the core swap mathematics to [`Self::simulate_swap_through_ticks`], then wraps
    /// the results in a [`PoolSwap`] event structure with full metadata.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Pool metadata is missing or invalid.
    /// - The price limit is violated.
    /// - Fee or liquidity calculations overflow.
    ///
    /// Propagates failures from [`Self::simulate_swap_through_ticks`].
    pub fn execute_swap(
        &mut self,
        sender: Address,
        recipient: Address,
        block: BlockPosition,
        zero_for_one: bool,
        amount_specified: I256,
        sqrt_price_limit_x96: U160,
    ) -> anyhow::Result<PoolSwap> {
        self.check_if_initialized(PoolEventKind::Swap)?;

        let swap_quote = self.simulate_swap_through_ticks(
            amount_specified,
            zero_for_one,
            sqrt_price_limit_x96,
            false,
        )?;

        self.apply_swap_quote(&swap_quote);

        let swap_event = PoolSwap::new(
            Arc::clone(&self.pool.chain),
            Arc::clone(&self.pool.dex),
            self.pool.instrument_id,
            self.pool.pool_identifier,
            block.number,
            block.transaction_hash,
            block.transaction_index,
            block.log_index,
            self.pool.ts_init, // ts_event (simulated; pool init time)
            self.pool.ts_init, // ts_init
            sender,
            recipient,
            swap_quote.amount0,
            swap_quote.amount1,
            self.state.price_sqrt_ratio_x96,
            self.tick_map.liquidity,
            self.state.current_tick,
        );

        Ok(swap_event)
    }

    // panics-doc-ok (transitive via SwapSimulation::new)
    /// Core **read-only** swap simulation engine implementing `UniswapV3` mathematics.
    ///
    /// This method performs a complete swap simulation without modifying pool state,
    /// working entirely on stack-allocated local copies of state variables. It returns
    /// a [`SwapQuote`] containing all swap results and profiling data,
    /// including a complete audit trail of crossed ticks.
    ///
    /// # Algorithm Overview
    ///
    /// 1. **Iterative price curve traversal**: Walks through liquidity ranges until
    ///    the input/output amount is exhausted or the price limit is reached
    /// 2. **Tick crossing tracking**: When crossing initialized tick boundaries, records
    ///    the crossing in `crossed_ticks` vector with complete state snapshot (tick, direction, fee growth)
    /// 3. **Local liquidity updates**: Tracks liquidity changes in local variables by reading
    ///    `liquidity_net` from tick map (read-only, no mutations)
    /// 4. **Fee calculation**: Splits fees between LPs and protocol, accumulates in local variables
    /// 5. **Quote assembly**: Returns [`SwapQuote`] with amounts, prices, fees, and crossed tick data
    ///
    /// When `traverse_empty_ranges` is set, the walk continues across zero-liquidity ranges
    /// to `sqrt_price_limit_x96` even after the amount is exhausted. This reproduces a
    /// historical swap whose recorded amount (the on-chain consumed amount) runs out at the
    /// last liquid tick before an empty range to the boundary; forward simulation leaves it
    /// unset so the swap stops where the amount is spent, matching `UniswapV3`. With an exact
    /// input, it also charges any input left at `sqrt_price_limit_x96` as fee, because the chain
    /// consumed the recorded amount in full.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The price limit violates the swap direction or protocol bounds.
    /// - Fee growth arithmetic overflows when scaling by liquidity.
    /// - Swap step calculations fail.
    /// - A swap iteration makes no progress: price, tick, and remaining amount are all unchanged.
    ///
    /// # Panics
    ///
    /// Panics if the pool fee has not been initialized.
    pub fn simulate_swap_through_ticks(
        &self,
        amount_specified: I256,
        zero_for_one: bool,
        sqrt_price_limit_x96: U160,
        traverse_empty_ranges: bool,
    ) -> anyhow::Result<SwapQuote> {
        self.validate_price_limit(sqrt_price_limit_x96, zero_for_one, true)?;

        let simulation = SwapSimulation::new(
            self,
            amount_specified,
            zero_for_one,
            sqrt_price_limit_x96,
            traverse_empty_ranges,
        );

        simulation.run()
    }

    /// Applies a swap quote to the pool state (mutations only, no simulation).
    ///
    /// # Panics
    ///
    /// Panics if applying a tick-crossing liquidity delta overflows or underflows,
    /// which indicates internal tick-map inconsistency rather than a recoverable
    /// replay error.
    pub fn apply_swap_quote(&mut self, swap_quote: &SwapQuote) {
        self.state.current_tick = swap_quote.tick_after;
        self.state.price_sqrt_ratio_x96 = swap_quote.sqrt_price_after_x96;

        self.apply_swap_quote_fee_state(swap_quote);

        for crossed in &swap_quote.crossed_ticks {
            let liquidity_net =
                self.tick_map
                    .cross_tick(crossed.tick, crossed.fee_growth_0, crossed.fee_growth_1);

            self.tick_map.liquidity = if crossed.zero_for_one {
                liquidity_math_add(self.tick_map.liquidity, -liquidity_net)
            } else {
                liquidity_math_add(self.tick_map.liquidity, liquidity_net)
            };
        }

        self.analytics.total_swaps += 1;

        debug_assert_eq!(
            self.tick_map.liquidity, swap_quote.liquidity_after,
            "Liquidity mismatch in apply_swap_quote: computed={}, quote={}",
            self.tick_map.liquidity, swap_quote.liquidity_after
        );
    }

    fn apply_swap_quote_fee_state(&mut self, swap_quote: &SwapQuote) {
        if swap_quote.amount0.is_zero() && swap_quote.amount1.is_zero() {
            return;
        }

        if swap_quote.zero_for_one() {
            self.state.fee_growth_global_0 = swap_quote.fee_growth_global_after;
            self.state.protocol_fees_token0 += swap_quote.protocol_fee;
        } else {
            self.state.fee_growth_global_1 = swap_quote.fee_growth_global_after;
            self.state.protocol_fees_token1 += swap_quote.protocol_fee;
        }
    }

    /// Wraps a low-level [`LiquidityMathError`](super::error::LiquidityMathError) into a
    /// [`PoolProfilerError`] carrying the supplied event location, leaving non-liquidity
    /// errors untouched.
    #[must_use]
    pub fn wrap_liquidity_error(err: anyhow::Error, location: PoolEventLocation) -> anyhow::Error {
        match err.downcast::<super::error::LiquidityMathError>() {
            Ok(math_err) => anyhow::Error::from(liquidity_error_with_location(math_err, location)),
            Err(other) => other,
        }
    }

    // panics-doc-ok (transitive via simulate_swap_through_ticks)
    /// Returns a swap quote without modifying pool state.
    ///
    /// This method simulates a swap and provides detailed profiling metrics including:
    /// - Amounts of tokens that would be exchanged
    /// - Price before and after the swap
    /// - Fee breakdown (LP fees and protocol fees)
    /// - List of crossed ticks with state snapshots
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The profiler is not initialized or the amount is zero.
    /// - The price limit violates the swap direction or protocol bounds.
    /// - Fee growth arithmetic overflows when scaling by liquidity.
    /// - Swap step calculations fail.
    /// - A swap iteration makes no progress.
    ///
    /// # Panics
    ///
    /// Panics if the pool fee has not been initialized.
    pub fn quote_swap(
        &self,
        amount_specified: I256,
        zero_for_one: bool,
        sqrt_price_limit_x96: Option<U160>,
    ) -> anyhow::Result<SwapQuote> {
        self.check_if_initialized(PoolEventKind::Swap)?;

        if amount_specified.is_zero() {
            anyhow::bail!("Cannot quote swap with zero amount");
        }

        if let Some(price_limit) = sqrt_price_limit_x96 {
            self.validate_price_limit(price_limit, zero_for_one, false)?;
        }

        let limit = sqrt_price_limit_x96.unwrap_or_else(|| {
            if zero_for_one {
                MIN_SQRT_RATIO + U160::from(1)
            } else {
                MAX_SQRT_RATIO - U160::from(1)
            }
        });

        self.simulate_swap_through_ticks(amount_specified, zero_for_one, limit, false)
    }

    /// Simulates an exact input swap (know input amount, calculate output amount).
    ///
    /// # Errors
    /// Returns an error if pool is not initialized, input is zero, or price limit is invalid.
    pub fn swap_exact_in(
        &self,
        amount_in: U256,
        zero_for_one: bool,
        sqrt_price_limit_x96: Option<U160>,
    ) -> anyhow::Result<SwapQuote> {
        // Positive = exact input.
        let amount_specified = I256::from(amount_in);
        let quote = self.quote_swap(amount_specified, zero_for_one, sqrt_price_limit_x96)?;

        Ok(quote)
    }

    /// Simulates an exact output swap (know output amount, calculate required input amount).
    ///
    /// # Errors
    /// Returns an error if pool is not initialized, output is zero, price limit is invalid, or
    /// insufficient liquidity exists to fulfill the exact output amount.
    pub fn swap_exact_out(
        &self,
        amount_out: U256,
        zero_for_one: bool,
        sqrt_price_limit_x96: Option<U160>,
    ) -> anyhow::Result<SwapQuote> {
        // Negative = exact output.
        let amount_specified = -I256::from(amount_out);
        let quote = self.quote_swap(amount_specified, zero_for_one, sqrt_price_limit_x96)?;
        quote.validate_exact_output(amount_out)?;

        Ok(quote)
    }

    /// Simulates a swap to move the pool price down to a target price.
    ///
    /// # Errors
    /// Returns an error if pool is not initialized or price limit is invalid.
    pub fn swap_to_lower_sqrt_price(
        &self,
        sqrt_price_limit_x96: U160,
    ) -> anyhow::Result<SwapQuote> {
        self.quote_swap(I256::MAX, true, Some(sqrt_price_limit_x96))
    }

    /// Simulates a swap to move the pool price up to a target price.
    ///
    /// # Errors
    /// Returns an error if pool is not initialized or price limit is invalid.
    pub fn swap_to_higher_sqrt_price(
        &self,
        sqrt_price_limit_x96: U160,
    ) -> anyhow::Result<SwapQuote> {
        self.quote_swap(I256::MAX, false, Some(sqrt_price_limit_x96))
    }

    /// Finds the maximum trade size that produces a target slippage (including fees).
    ///
    /// Uses binary search to find the largest trade size that results in slippage
    /// at or below the target. The method iteratively simulates swaps at different
    /// sizes until it converges to the optimal size within the specified tolerance.
    ///
    /// # Returns
    /// The maximum trade size (U256) that produces the target slippage
    ///
    /// # Errors
    /// Returns an error if:
    /// - Impact is zero or exceeds 100% (10000 bps).
    /// - Pool is not initialized.
    /// - Swap simulations fail.
    pub fn size_for_impact_bps(&self, impact_bps: u32, zero_for_one: bool) -> anyhow::Result<U256> {
        let config = size_estimator::EstimationConfig::default();
        size_estimator::size_for_impact_bps(self, impact_bps, zero_for_one, &config)
    }

    /// Finds the maximum trade size with search diagnostics.
    /// This is the detailed version of [`Self::size_for_impact_bps`] that returns
    /// extensive information about the search process.It is useful for debugging,
    /// monitoring, and analyzing search behavior in production.
    ///
    /// # Returns
    /// Detailed result with size and search diagnostics
    ///
    /// # Errors
    /// Returns an error if:
    /// - Impact is zero or exceeds 100% (10000 bps).
    /// - Pool is not initialized.
    /// - Swap simulations fail.
    pub fn size_for_impact_bps_detailed(
        &self,
        impact_bps: u32,
        zero_for_one: bool,
    ) -> anyhow::Result<size_estimator::SizeForImpactResult> {
        let config = size_estimator::EstimationConfig::default();
        size_estimator::size_for_impact_bps_detailed(self, impact_bps, zero_for_one, &config)
    }

    /// Validates that the price limit is in the swap direction and strictly inside the
    /// `(MIN_SQRT_RATIO, MAX_SQRT_RATIO)` range. The current price is valid when `allow_equal` is
    /// set for direct simulation or replay; otherwise the direction check matches Uniswap V3.
    ///
    /// # Errors
    /// Returns an error if price limit violates swap direction or range constraints.
    fn validate_price_limit(
        &self,
        limit_price_sqrt: U160,
        zero_for_one: bool,
        allow_equal: bool,
    ) -> anyhow::Result<()> {
        if zero_for_one {
            // Swapping token0 for token1: price must decrease
            if limit_price_sqrt > self.state.price_sqrt_ratio_x96
                || (!allow_equal && limit_price_sqrt == self.state.price_sqrt_ratio_x96)
            {
                anyhow::bail!("Price limit must be less than current price for zero_for_one swaps");
            }

            if limit_price_sqrt <= MIN_SQRT_RATIO {
                anyhow::bail!(
                    "Price limit {limit_price_sqrt} must be greater than MIN_SQRT_RATIO {MIN_SQRT_RATIO}"
                );
            }
        } else {
            // Swapping token1 for token0: price must increase
            if limit_price_sqrt < self.state.price_sqrt_ratio_x96
                || (!allow_equal && limit_price_sqrt == self.state.price_sqrt_ratio_x96)
            {
                anyhow::bail!(
                    "Price limit must be greater than current price for one_for_zero swaps"
                );
            }

            if limit_price_sqrt >= MAX_SQRT_RATIO {
                anyhow::bail!(
                    "Price limit {limit_price_sqrt} must be less than MAX_SQRT_RATIO {MAX_SQRT_RATIO}"
                );
            }
        }

        Ok(())
    }

    /// Processes a mint (liquidity add) event from historical data.
    ///
    /// Updates pool state when liquidity is added to a position, validates ticks,
    /// and delegates to internal liquidity management methods.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Pool is not initialized.
    /// - Tick range is invalid or not properly spaced.
    /// - Position updates fail.
    pub fn process_mint(&mut self, update: &PoolLiquidityUpdate) -> anyhow::Result<()> {
        self.check_if_initialized(PoolEventKind::Mint)?;

        if self.check_if_already_processed(update.block, update.transaction_index, update.log_index)
        {
            return Ok(());
        }

        self.validate_ticks(update.tick_lower, update.tick_upper)?;
        let location = self.event_location(
            PoolEventKind::Mint,
            update.block,
            update.transaction_index,
            update.log_index,
        );
        self.add_liquidity(
            &update.owner,
            update.tick_lower,
            update.tick_upper,
            update.position_liquidity,
            update.amount0,
            update.amount1,
        )
        .map_err(|e| Self::wrap_liquidity_error(e, location))?;

        self.analytics.total_mints += 1;
        self.last_processed_event = Some(
            BlockPosition::new(
                update.block,
                update.transaction_hash.clone(),
                update.transaction_index,
                update.log_index,
            )
            .with_block_hash(update.block_hash.clone()),
        );
        self.last_processed_ts = Some(update.ts_event);
        self.update_reporter_if_enabled(update.block);
        self.update_liquidity_analytics();

        Ok(())
    }

    /// Adds liquidity to a position.
    ///
    /// Updates position state, tracks deposited amounts, and manages tick maps.
    /// Called by both historical event processing and simulated operations.
    fn add_liquidity(
        &mut self,
        owner: &Address,
        tick_lower: i32,
        tick_upper: i32,
        liquidity: u128,
        amount0: U256,
        amount1: U256,
    ) -> anyhow::Result<()> {
        let liquidity_delta = i128::try_from(liquidity)
            .map_err(|_| anyhow::anyhow!("Liquidity {liquidity} exceeds i128::MAX"))?;
        self.update_position(
            owner,
            tick_lower,
            tick_upper,
            liquidity_delta,
            amount0,
            amount1,
        )?;

        // Track deposited amounts
        self.analytics.total_amount0_deposited += amount0;
        self.analytics.total_amount1_deposited += amount1;

        Ok(())
    }

    /// Executes a simulated mint (liquidity addition) operation.
    ///
    /// Calculates required token amounts for the specified liquidity amount,
    /// updates pool state, and returns the resulting mint event.
    /// Rejects the mint before changing pool state if the resulting gross liquidity at either
    /// boundary tick exceeds the pool's maximum liquidity per tick.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Pool is not initialized.
    /// - Tick range is invalid.
    /// - Amount calculations fail.
    /// - Resulting tick liquidity exceeds the per-tick limit, or a liquidity calculation overflows.
    pub fn execute_mint(
        &mut self,
        recipient: Address,
        block: BlockPosition,
        tick_lower: i32,
        tick_upper: i32,
        liquidity: u128,
    ) -> anyhow::Result<PoolLiquidityUpdate> {
        self.check_if_initialized(PoolEventKind::Mint)?;

        self.validate_ticks(tick_lower, tick_upper)?;
        let (amount0, amount1) = get_amounts_for_liquidity(
            self.state.price_sqrt_ratio_x96,
            tick_lower,
            tick_upper,
            liquidity,
            true,
        );
        self.add_liquidity(
            &recipient, tick_lower, tick_upper, liquidity, amount0, amount1,
        )?;

        self.analytics.total_mints += 1;

        let event = PoolLiquidityUpdate::new(
            Arc::clone(&self.pool.chain),
            Arc::clone(&self.pool.dex),
            self.pool.instrument_id,
            self.pool.pool_identifier,
            PoolLiquidityUpdateType::Mint,
            block.number,
            block.transaction_hash,
            block.transaction_index,
            block.log_index,
            None,
            recipient,
            liquidity,
            amount0,
            amount1,
            tick_lower,
            tick_upper,
            self.pool.ts_init, // ts_event (simulated; pool init time)
            self.pool.ts_init, // ts_init
        );

        Ok(event)
    }

    /// Processes a burn (liquidity removal) event from historical data.
    ///
    /// Updates pool state when liquidity is removed from a position. Uses negative
    /// liquidity delta to reduce the position size and tracks withdrawn amounts.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Pool is not initialized.
    /// - Tick range is invalid.
    /// - Position updates fail.
    pub fn process_burn(&mut self, update: &PoolLiquidityUpdate) -> anyhow::Result<()> {
        self.check_if_initialized(PoolEventKind::Burn)?;

        if self.check_if_already_processed(update.block, update.transaction_index, update.log_index)
        {
            return Ok(());
        }

        self.validate_ticks(update.tick_lower, update.tick_upper)?;

        // Update the position with a negative liquidity delta for the burn
        let liquidity_delta = i128::try_from(update.position_liquidity).map_err(|_| {
            anyhow::anyhow!("Liquidity {} exceeds i128::MAX", update.position_liquidity)
        })?;

        let location = self.event_location(
            PoolEventKind::Burn,
            update.block,
            update.transaction_index,
            update.log_index,
        );

        self.update_position(
            &update.owner,
            update.tick_lower,
            update.tick_upper,
            -liquidity_delta,
            update.amount0,
            update.amount1,
        )
        .map_err(|e| Self::wrap_liquidity_error(e, location))?;

        self.analytics.total_burns += 1;
        self.last_processed_event = Some(
            BlockPosition::new(
                update.block,
                update.transaction_hash.clone(),
                update.transaction_index,
                update.log_index,
            )
            .with_block_hash(update.block_hash.clone()),
        );
        self.last_processed_ts = Some(update.ts_event);
        self.update_reporter_if_enabled(update.block);
        self.update_liquidity_analytics();

        Ok(())
    }

    /// Executes a simulated burn (liquidity removal) operation.
    ///
    /// Calculates token amounts that would be withdrawn for the specified liquidity,
    /// updates pool state, and returns the resulting burn event.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Pool is not initialized.
    /// - Tick range is invalid.
    /// - Amount calculations fail.
    /// - Insufficient liquidity in position.
    pub fn execute_burn(
        &mut self,
        recipient: Address,
        block: BlockPosition,
        tick_lower: i32,
        tick_upper: i32,
        liquidity: u128,
    ) -> anyhow::Result<PoolLiquidityUpdate> {
        self.check_if_initialized(PoolEventKind::Burn)?;

        self.validate_ticks(tick_lower, tick_upper)?;
        let (amount0, amount1) = get_amounts_for_liquidity(
            self.state.price_sqrt_ratio_x96,
            tick_lower,
            tick_upper,
            liquidity,
            false,
        );

        // Update the position with a negative liquidity delta for the burn
        let liquidity_delta = i128::try_from(liquidity)
            .map_err(|_| anyhow::anyhow!("Liquidity {liquidity} exceeds i128::MAX"))?;
        self.update_position(
            &recipient,
            tick_lower,
            tick_upper,
            -liquidity_delta,
            amount0,
            amount1,
        )?;

        self.analytics.total_burns += 1;

        let event = PoolLiquidityUpdate::new(
            Arc::clone(&self.pool.chain),
            Arc::clone(&self.pool.dex),
            self.pool.instrument_id,
            self.pool.pool_identifier,
            PoolLiquidityUpdateType::Burn,
            block.number,
            block.transaction_hash,
            block.transaction_index,
            block.log_index,
            None,
            recipient,
            liquidity,
            amount0,
            amount1,
            tick_lower,
            tick_upper,
            self.pool.ts_init, // ts_event (simulated; pool init time)
            self.pool.ts_init, // ts_init
        );

        Ok(event)
    }

    /// Processes a fee collect event from historical data.
    ///
    /// Updates position state when accumulated fees are collected. Finds the
    /// position and delegates fee collection to the position object.
    ///
    /// Note: Tick validation is intentionally skipped to match Uniswap V3 behavior.
    /// Invalid positions have no fees to collect, so they're silently ignored.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Pool is not initialized.
    pub fn process_collect(&mut self, collect: &PoolFeeCollect) -> anyhow::Result<()> {
        self.check_if_initialized(PoolEventKind::Collect)?;

        if self.check_if_already_processed(
            collect.block,
            collect.transaction_index,
            collect.log_index,
        ) {
            return Ok(());
        }

        let position_key =
            PoolPosition::get_position_key(&collect.owner, collect.tick_lower, collect.tick_upper);
        if let Some(position) = self.positions.get_mut(&position_key) {
            position.collect_fees(collect.amount0, collect.amount1);
        }

        // Cleanup position if it became empty after collecting all fees
        self.cleanup_position_if_empty(&position_key);

        self.analytics.total_amount0_collected += U256::from(collect.amount0);
        self.analytics.total_amount1_collected += U256::from(collect.amount1);

        self.analytics.total_fee_collects += 1;
        self.last_processed_event = Some(
            BlockPosition::new(
                collect.block,
                collect.transaction_hash.clone(),
                collect.transaction_index,
                collect.log_index,
            )
            .with_block_hash(collect.block_hash.clone()),
        );
        self.last_processed_ts = Some(collect.ts_event);
        self.update_reporter_if_enabled(collect.block);
        self.update_liquidity_analytics();

        Ok(())
    }

    /// Applies a protocol-fee configuration change from a `SetFeeProtocol` event.
    ///
    /// Applies the DEX-specific protocol-fee representation so subsequent swap and flash fee
    /// splitting uses the correct setting. Not gated on pool initialization, since a protocol-fee
    /// change is independent of the pool's price/liquidity state.
    ///
    /// # Errors
    ///
    /// Returns an error if a Uniswap V3 fee protocol update cannot be packed into one byte.
    pub fn process_fee_protocol_update(
        &mut self,
        update: &PoolFeeProtocolUpdate,
    ) -> anyhow::Result<()> {
        if self.check_if_already_processed(update.block, update.transaction_index, update.log_index)
        {
            return Ok(());
        }

        if update.dex.name == DexType::PancakeSwapV3 {
            self.state
                .set_protocol_fee_basis_points(update.fee_protocol0_new, update.fee_protocol1_new);
        } else {
            let fee_protocol = update
                .uniswap_v3_packed()
                .ok_or_else(|| anyhow::anyhow!("invalid Uniswap V3 fee protocol update"))?;
            self.state.set_uniswap_v3_fee_protocol(fee_protocol);
        }

        self.last_processed_event = Some(
            BlockPosition::new(
                update.block,
                update.transaction_hash.clone(),
                update.transaction_index,
                update.log_index,
            )
            .with_block_hash(update.block_hash.clone()),
        );
        self.last_processed_ts = Some(update.ts_event);
        self.update_reporter_if_enabled(update.block);

        Ok(())
    }

    /// Applies a protocol-fee withdrawal from a `CollectProtocol` event.
    ///
    /// Decrements the accrued protocol-fee balances by the withdrawn amounts, leaving the on-chain
    /// remainder (Uniswap V3 keeps one wei in each slot to save gas). Saturating subtraction guards
    /// against replay accrual lagging behind the on-chain balance. Not gated on pool initialization,
    /// since the protocol-fee balances are independent of the pool's price/liquidity state.
    ///
    /// This function does not return an error; the `Result` keeps the signature uniform with the
    /// other `process_*` event handlers.
    #[allow(
        clippy::missing_errors_doc,
        reason = "protocol fee collection only updates in-memory state"
    )]
    pub fn process_fee_protocol_collect(
        &mut self,
        collect: &PoolFeeProtocolCollect,
    ) -> anyhow::Result<()> {
        if self.check_if_already_processed(
            collect.block,
            collect.transaction_index,
            collect.log_index,
        ) {
            return Ok(());
        }

        self.state.protocol_fees_token0 = self
            .state
            .protocol_fees_token0
            .saturating_sub(U256::from(collect.amount0));
        self.state.protocol_fees_token1 = self
            .state
            .protocol_fees_token1
            .saturating_sub(U256::from(collect.amount1));

        self.last_processed_event = Some(
            BlockPosition::new(
                collect.block,
                collect.transaction_hash.clone(),
                collect.transaction_index,
                collect.log_index,
            )
            .with_block_hash(collect.block_hash.clone()),
        );
        self.last_processed_ts = Some(collect.ts_event);
        self.update_reporter_if_enabled(collect.block);

        Ok(())
    }

    /// Processes a flash loan event from historical data.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Pool has no active liquidity.
    /// - Fee growth arithmetic overflows.
    pub fn process_flash(&mut self, flash: &PoolFlash) -> anyhow::Result<()> {
        self.check_if_initialized(PoolEventKind::Flash)?;

        if self.check_if_already_processed(flash.block, flash.transaction_index, flash.log_index) {
            return Ok(());
        }

        self.update_flash_state(flash.paid0, flash.paid1)?;

        self.analytics.total_flashes += 1;
        self.last_processed_event = Some(
            BlockPosition::new(
                flash.block,
                flash.transaction_hash.clone(),
                flash.transaction_index,
                flash.log_index,
            )
            .with_block_hash(flash.block_hash.clone()),
        );
        self.last_processed_ts = Some(flash.ts_event);
        self.update_reporter_if_enabled(flash.block);
        self.update_liquidity_analytics();

        Ok(())
    }

    /// Executes a simulated flash loan operation and returns the resulting event.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Mathematical operations overflow when calculating fees.
    /// - Pool has no active liquidity.
    /// - Fee growth arithmetic overflows.
    ///
    /// # Panics
    ///
    /// Panics if the pool fee has not been set.
    pub fn execute_flash(
        &mut self,
        sender: Address,
        recipient: Address,
        block: BlockPosition,
        amount0: U256,
        amount1: U256,
    ) -> anyhow::Result<PoolFlash> {
        self.check_if_initialized(PoolEventKind::Flash)?;

        let fee_tier = self.pool.fee.expect("Pool fee should be initialized");

        // Calculate fees or paid0/paid1
        let paid0 = if amount0 > U256::ZERO {
            FullMath::mul_div_rounding_up(amount0, U256::from(fee_tier), U256::from(1_000_000))?
        } else {
            U256::ZERO
        };

        let paid1 = if amount1 > U256::ZERO {
            FullMath::mul_div_rounding_up(amount1, U256::from(fee_tier), U256::from(1_000_000))?
        } else {
            U256::ZERO
        };

        self.update_flash_state(paid0, paid1)?;
        self.analytics.total_flashes += 1;

        let flash_event = PoolFlash::new(
            Arc::clone(&self.pool.chain),
            Arc::clone(&self.pool.dex),
            self.pool.instrument_id,
            self.pool.pool_identifier,
            block.number,
            block.transaction_hash,
            block.transaction_index,
            block.log_index,
            self.pool.ts_init, // ts_event (simulated; pool init time)
            self.pool.ts_init, // ts_init
            sender,
            recipient,
            amount0,
            amount1,
            paid0,
            paid1,
        );

        Ok(flash_event)
    }

    /// Core flash loan state update logic.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - No active liquidity in pool.
    /// - Fee growth arithmetic overflows.
    fn update_flash_state(&mut self, paid0: U256, paid1: U256) -> anyhow::Result<()> {
        let liquidity = self.tick_map.liquidity;
        if liquidity == 0 {
            anyhow::bail!("No liquidity")
        }

        let fee_protocol_0 = self.state.uniswap_v3_fee_protocol(true);
        let fee_protocol_1 = self.state.uniswap_v3_fee_protocol(false);
        let fee_protocol0_basis_points = self.state.fee_protocol_basis_points(true);
        let fee_protocol1_basis_points = self.state.fee_protocol_basis_points(false);

        // Process token0 fees
        if paid0 > U256::ZERO {
            let protocol_fee_0 =
                Self::protocol_fee_delta(paid0, fee_protocol_0, fee_protocol0_basis_points)?;

            if protocol_fee_0 > U256::ZERO {
                self.state.protocol_fees_token0 += protocol_fee_0;
            }

            let lp_fee_0 = paid0 - protocol_fee_0;
            let delta = FullMath::mul_div(lp_fee_0, Q128, U256::from(liquidity))?;
            self.state.fee_growth_global_0 += delta;
        }

        // Process token1 fees
        if paid1 > U256::ZERO {
            let protocol_fee_1 =
                Self::protocol_fee_delta(paid1, fee_protocol_1, fee_protocol1_basis_points)?;

            if protocol_fee_1 > U256::ZERO {
                self.state.protocol_fees_token1 += protocol_fee_1;
            }

            let lp_fee_1 = paid1 - protocol_fee_1;
            let delta = FullMath::mul_div(lp_fee_1, Q128, U256::from(liquidity))?;
            self.state.fee_growth_global_1 += delta;
        }

        Ok(())
    }

    fn protocol_fee_delta(
        fee_amount: U256,
        uniswap_v3_fee_protocol: u8,
        fee_protocol_basis_points: Option<u32>,
    ) -> anyhow::Result<U256> {
        if let Some(basis_points) = fee_protocol_basis_points {
            return FullMath::mul_div(
                fee_amount,
                U256::from(basis_points),
                U256::from(PROTOCOL_FEE_BASIS_POINTS_DENOMINATOR),
            );
        }

        if uniswap_v3_fee_protocol > 0 {
            Ok(fee_amount / U256::from(uniswap_v3_fee_protocol))
        } else {
            Ok(U256::ZERO)
        }
    }

    /// Updates position state and tick maps when liquidity changes.
    ///
    /// Core internal method that handles position updates for both mints and burns.
    /// Updates tick maps, position tracking, fee growth, and active liquidity.
    fn update_position(
        &mut self,
        owner: &Address,
        tick_lower: i32,
        tick_upper: i32,
        liquidity_delta: i128,
        amount0: U256,
        amount1: U256,
    ) -> anyhow::Result<()> {
        let current_tick = self.state.current_tick;
        let position_key = PoolPosition::get_position_key(owner, tick_lower, tick_upper);

        let new_active_liquidity =
            self.validate_position_update(&position_key, tick_lower, tick_upper, liquidity_delta)?;

        let position = self
            .positions
            .entry(position_key)
            .or_insert(PoolPosition::new(*owner, tick_lower, tick_upper, 0));

        // Update tickmaps.
        let flipped_lower = self.tick_map.update(
            tick_lower,
            current_tick,
            liquidity_delta,
            false,
            self.state.fee_growth_global_0,
            self.state.fee_growth_global_1,
        );
        let flipped_upper = self.tick_map.update(
            tick_upper,
            current_tick,
            liquidity_delta,
            true,
            self.state.fee_growth_global_0,
            self.state.fee_growth_global_1,
        );

        let (fee_growth_inside_0, fee_growth_inside_1) = self.tick_map.get_fee_growth_inside(
            tick_lower,
            tick_upper,
            current_tick,
            self.state.fee_growth_global_0,
            self.state.fee_growth_global_1,
        );
        position.update_fees(fee_growth_inside_0, fee_growth_inside_1);
        position.update_liquidity(liquidity_delta);
        position.update_amounts(liquidity_delta, amount0, amount1);

        if let Some(active_liquidity) = new_active_liquidity {
            self.tick_map.liquidity = active_liquidity;
        }

        // Clear the ticks if they are flipped and burned
        if liquidity_delta < 0 && flipped_lower {
            self.tick_map.clear(tick_lower);
        }

        if liquidity_delta < 0 && flipped_upper {
            self.tick_map.clear(tick_upper);
        }

        Ok(())
    }

    /// Removes position from tracking if it's completely empty.
    ///
    /// This prevents accumulation of positions in the memory that are not used anymore.
    fn cleanup_position_if_empty(&mut self, position_key: &str) {
        if let Some(position) = self.positions.get(position_key)
            && position.is_empty()
        {
            log::debug!(
                "CLEANING UP EMPTY POSITION: owner={}, ticks=[{}, {}]",
                position.owner,
                position.tick_lower,
                position.tick_upper,
            );
            self.positions.remove(position_key);
        }
    }

    /// Calculates the liquidity utilization rate for the pool.
    ///
    /// The utilization rate measures what fraction of total deployed liquidity
    /// is currently active (in-range and earning fees) at the current price tick.
    /// Returns zero when no position liquidity is tracked, otherwise truncates to six decimal places.
    /// Partial-history replay can produce values above one when active liquidity includes positions
    /// whose mint events were not replayed.
    #[must_use]
    pub fn liquidity_utilization_rate(&self) -> f64 {
        const PRECISION: u32 = 1_000_000; // 6 decimal places

        let total_liquidity = self.get_total_liquidity();
        let active_liquidity = self.get_active_liquidity();

        if total_liquidity == U256::ZERO {
            return 0.0;
        }

        let ratio = FullMath::mul_div(
            U256::from(active_liquidity),
            U256::from(PRECISION),
            total_liquidity,
        )
        .unwrap_or(U256::ZERO);

        f64::from(ratio) / f64::from(PRECISION)
    }

    /// Validates tick range for position operations.
    ///
    /// Ensures ticks are properly ordered, aligned to tick spacing, and within
    /// valid bounds. Used by all position-related operations.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - `tick_lower >= tick_upper` (invalid range).
    /// - Ticks are not multiples of pool's tick spacing.
    /// - Ticks are outside `MIN_TICK/MAX_TICK` bounds.
    fn validate_ticks(&self, tick_lower: i32, tick_upper: i32) -> anyhow::Result<()> {
        if tick_lower >= tick_upper {
            anyhow::bail!("Invalid tick range: {tick_lower} >= {tick_upper}")
        }

        if tick_lower % self.pool.tick_spacing.unwrap() as i32 != 0
            || tick_upper % self.pool.tick_spacing.unwrap() as i32 != 0
        {
            anyhow::bail!(
                "Ticks {tick_lower} and {tick_upper} must be multiples of the tick spacing"
            )
        }

        if tick_lower < PoolTick::MIN_TICK || tick_upper > PoolTick::MAX_TICK {
            anyhow::bail!("Invalid tick bounds for {tick_lower} and {tick_upper}");
        }

        Ok(())
    }

    /// Updates all liquidity analytics.
    fn update_liquidity_analytics(&mut self) {
        self.analytics.liquidity_utilization_rate = self.liquidity_utilization_rate();
    }

    /// Returns the pool's active liquidity tracked by the tick map.
    ///
    /// This represents the effective liquidity available for trading at the current price.
    /// The tick map maintains this value efficiently by updating it during tick crossings
    /// as the price moves through different ranges.
    ///
    /// # Returns
    /// The active liquidity (u128) at the current tick from the tick map
    #[must_use]
    pub fn get_active_liquidity(&self) -> u128 {
        self.tick_map.liquidity
    }

    /// Calculates total liquidity by summing all individual positions at the current tick.
    ///
    /// This computes liquidity by iterating through all positions and summing those that
    /// span the current tick. Unlike [`Self::get_active_liquidity`], which returns the maintained
    /// tick map value, this method performs a fresh calculation from position data.
    #[must_use]
    pub fn get_total_liquidity_from_active_positions(&self) -> u128 {
        self.positions
            .values()
            .filter(|position| {
                position.liquidity > 0
                    && position.tick_lower <= self.state.current_tick
                    && self.state.current_tick < position.tick_upper
            })
            .map(|position| position.liquidity)
            .sum()
    }

    /// Calculates total liquidity across all positions, regardless of range status.
    #[must_use]
    pub fn get_total_liquidity(&self) -> U256 {
        self.positions
            .values()
            .map(|position| U256::from(position.liquidity))
            .fold(U256::ZERO, |acc, liq| acc + liq)
    }

    /// Restores the profiler state from a saved snapshot.
    ///
    /// This method allows resuming profiling from a previously saved state,
    /// enabling incremental processing without reprocessing all historical events.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Tick insertion into the tick map fails.
    ///
    /// # Panics
    ///
    /// Panics if the pool's tick spacing is not set.
    pub fn restore_from_snapshot(&mut self, snapshot: PoolSnapshot) -> anyhow::Result<()> {
        let liquidity = snapshot.state.liquidity;

        // Restore state
        self.state = snapshot.state;

        // Restore analytics (skip duration fields as they're debug-only)
        self.analytics.total_amount0_deposited = snapshot.analytics.total_amount0_deposited;
        self.analytics.total_amount1_deposited = snapshot.analytics.total_amount1_deposited;
        self.analytics.total_amount0_collected = snapshot.analytics.total_amount0_collected;
        self.analytics.total_amount1_collected = snapshot.analytics.total_amount1_collected;
        self.analytics.total_swaps = snapshot.analytics.total_swaps;
        self.analytics.total_mints = snapshot.analytics.total_mints;
        self.analytics.total_burns = snapshot.analytics.total_burns;
        self.analytics.total_fee_collects = snapshot.analytics.total_fee_collects;
        self.analytics.total_flashes = snapshot.analytics.total_flashes;

        // Rebuild positions AHashMap
        self.positions.clear();

        for position in snapshot.positions {
            let key = PoolPosition::get_position_key(
                &position.owner,
                position.tick_lower,
                position.tick_upper,
            );
            self.positions.insert(key, position);
        }

        // Rebuild tick_map
        self.tick_map = TickMap::new(
            self.pool
                .tick_spacing
                .expect("Pool tick spacing must be set"),
        );

        for tick in snapshot.ticks {
            self.tick_map.restore_tick(tick);
        }

        // Restore active liquidity
        self.tick_map.liquidity = liquidity;

        // Set last processed event
        self.last_processed_event = Some(snapshot.block_position);
        self.last_processed_ts = Some(snapshot.ts_event);

        // Mark as initialized
        self.is_initialized = true;

        // Recalculate analytics
        self.update_liquidity_analytics();

        Ok(())
    }

    /// Gets a list of all initialized tick values.
    ///
    /// Returns tick values that have been initialized (have liquidity positions).
    /// Useful for understanding the liquidity distribution across price ranges.
    #[must_use]
    pub fn get_active_tick_values(&self) -> Vec<i32> {
        self.tick_map
            .get_all_ticks()
            .iter()
            .filter(|(_, tick)| self.tick_map.is_tick_initialized(tick.value))
            .map(|(tick_value, _)| *tick_value)
            .collect()
    }

    /// Gets the number of active ticks.
    #[must_use]
    pub fn get_active_tick_count(&self) -> usize {
        self.tick_map.active_tick_count()
    }

    /// Gets tick information for a specific tick value.
    ///
    /// Returns the tick data structure containing liquidity and fee information
    /// for the specified tick, if it exists.
    #[must_use]
    pub fn get_tick(&self, tick: i32) -> Option<&PoolTick> {
        self.tick_map.get_tick(tick)
    }

    /// Gets the current tick position of the pool.
    ///
    /// Returns the tick that corresponds to the current pool price.
    /// The pool must be initialized before calling this method.
    #[must_use]
    pub fn get_current_tick(&self) -> i32 {
        self.state.current_tick
    }

    /// Gets the total number of ticks tracked by the tick map.
    ///
    /// Returns count of all ticks that have ever been initialized,
    /// including those that may no longer have active liquidity.
    ///
    /// # Returns
    /// Total tick count in the tick map
    #[must_use]
    pub fn get_total_tick_count(&self) -> usize {
        self.tick_map.total_tick_count()
    }

    /// Gets position information for a specific owner and tick range.
    ///
    /// Looks up a position by its unique key (owner + tick range) and returns
    /// the position data if it exists.
    #[must_use]
    pub fn get_position(
        &self,
        owner: &Address,
        tick_lower: i32,
        tick_upper: i32,
    ) -> Option<&PoolPosition> {
        let position_key = PoolPosition::get_position_key(owner, tick_lower, tick_upper);
        self.positions.get(&position_key)
    }

    /// Returns a list of all currently active positions.
    ///
    /// Active positions are those with liquidity > 0 whose tick range includes
    /// the current pool tick, meaning they have tokens actively deployed in the pool
    /// and are earning fees from trades at the current price.
    ///
    /// # Returns
    ///
    /// A vector of references to active [`PoolPosition`] objects.
    #[must_use]
    pub fn get_active_positions(&self) -> Vec<&PoolPosition> {
        self.positions
            .values()
            .filter(|position| {
                let current_tick = self.get_current_tick();
                position.liquidity > 0
                    && position.tick_lower <= current_tick
                    && current_tick < position.tick_upper
            })
            .collect()
    }

    /// Returns a list of all positions tracked by the profiler.
    ///
    /// This includes both active and inactive positions, regardless of their
    /// liquidity or tick range relative to the current pool tick.
    ///
    /// # Returns
    ///
    /// A vector of references to all [`PoolPosition`] objects.
    #[must_use]
    pub fn get_all_positions(&self) -> Vec<&PoolPosition> {
        self.positions.values().collect()
    }

    /// Returns position keys for all tracked positions.
    #[must_use]
    pub fn get_all_position_keys(&self) -> Vec<(Address, i32, i32)> {
        self.get_all_positions()
            .iter()
            .map(|position| (position.owner, position.tick_lower, position.tick_upper))
            .collect()
    }

    /// Extracts a complete snapshot of the current pool state.
    ///
    /// Extracts and bundles the complete pool state including global variables,
    /// all liquidity positions, and the full tick distribution into a portable
    /// [`PoolSnapshot`] structure. This snapshot can be serialized, persisted
    /// to database, or used to restore pool state later.
    ///
    /// # Errors
    ///
    /// Returns an error if no events have been processed yet, since there is no event watermark to
    /// anchor the snapshot to.
    pub fn extract_snapshot(&self) -> anyhow::Result<PoolSnapshot> {
        let positions: Vec<_> = self.positions.values().cloned().collect();
        let ticks: Vec<_> = self.tick_map.get_all_ticks().values().copied().collect();

        let mut state = self.state.clone();
        state.liquidity = self.tick_map.liquidity;

        let last_processed_event = self
            .last_processed_event
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Cannot extract snapshot: no events processed yet"))?;

        Ok(PoolSnapshot::new(
            self.pool.instrument_id,
            state,
            positions,
            ticks,
            self.analytics.clone(),
            last_processed_event,
            self.last_processed_ts.unwrap_or(self.pool.ts_init), // ts_event (last processed event)
            self.last_processed_ts.unwrap_or(self.pool.ts_init), // ts_init
        ))
    }

    /// Gets the count of positions that are currently active.
    ///
    /// Active positions are those with liquidity > 0 and whose tick range
    /// includes the current pool tick (meaning they have tokens in the pool).
    #[must_use]
    pub fn get_total_active_positions(&self) -> usize {
        self.positions
            .iter()
            .filter(|(_, position)| {
                let current_tick = self.get_current_tick();
                position.liquidity > 0
                    && position.tick_lower <= current_tick
                    && current_tick < position.tick_upper
            })
            .count()
    }

    /// Gets the count of positions that are currently inactive.
    ///
    /// Inactive positions are those that exist but don't span the current tick,
    /// meaning their liquidity is entirely in one token or the other.
    #[must_use]
    pub fn get_total_inactive_positions(&self) -> usize {
        self.positions.len() - self.get_total_active_positions()
    }

    /// Estimates the total amount of token0 in the pool.
    ///
    /// Calculates token0 balance by summing:
    /// - Token0 amounts from all active liquidity positions
    /// - Accumulated trading fees (approximated from fee growth)
    /// - Protocol fees collected
    #[must_use]
    pub fn estimate_balance_of_token0(&self) -> U256 {
        let mut total_amount0 = U256::ZERO;
        let current_sqrt_price = self.state.price_sqrt_ratio_x96;
        let current_tick = self.state.current_tick;

        // 1. Calculate token0 from active liquidity positions
        for position in self.positions.values() {
            // Empty positions and positions below current price hold no token0
            if position.liquidity == 0 || position.tick_upper <= current_tick {
                continue;
            }

            if position.tick_lower > current_tick {
                // Position is above current price - all token0
                let sqrt_ratio_a = get_sqrt_ratio_at_tick(position.tick_lower);
                let sqrt_ratio_b = get_sqrt_ratio_at_tick(position.tick_upper);
                let amount0 =
                    get_amount0_delta(sqrt_ratio_a, sqrt_ratio_b, position.liquidity, true);
                total_amount0 += amount0;
            } else {
                // Position is active - token0 from current price to upper tick
                let sqrt_ratio_upper = get_sqrt_ratio_at_tick(position.tick_upper);
                let amount0 = get_amount0_delta(
                    current_sqrt_price,
                    sqrt_ratio_upper,
                    position.liquidity,
                    true,
                );
                total_amount0 += amount0;
            }
        }

        // 2. Add accumulated swap fees (fee_growth_global represents total fees accumulated)
        // Note: In a real pool, fees are distributed as liquidity, but for balance estimation
        // we can use a simplified approach by converting fee growth to token amounts
        let fee_growth_0 = self.state.fee_growth_global_0;
        if fee_growth_0 > U256::ZERO {
            // Convert fee growth to actual token amount using FullMath for precision
            // Fee growth is in Q128.128 format, so we need to scale it properly
            let active_liquidity = self.get_active_liquidity();
            if active_liquidity > 0 {
                // fee_growth_global is fees per unit of liquidity in Q128.128
                // To get total fees: mul_div(fee_growth, liquidity, 2^128)
                if let Ok(total_fees_0) =
                    FullMath::mul_div(fee_growth_0, U256::from(active_liquidity), Q128)
                {
                    total_amount0 += total_fees_0;
                }
            }
        }

        // 4. Add protocol fees
        total_amount0 += self.state.protocol_fees_token0;

        total_amount0
    }

    /// Estimates the total amount of token1 in the pool.
    ///
    /// Calculates token1 balance by summing:
    /// - Token1 amounts from all active liquidity positions
    /// - Accumulated trading fees (approximated from fee growth)
    /// - Protocol fees collected
    #[must_use]
    pub fn estimate_balance_of_token1(&self) -> U256 {
        let mut total_amount1 = U256::ZERO;
        let current_sqrt_price = self.state.price_sqrt_ratio_x96;
        let current_tick = self.state.current_tick;

        // 1. Calculate token1 from active liquidity positions
        for position in self.positions.values() {
            // Empty positions and positions above current price hold no token1
            if position.liquidity == 0 || position.tick_lower > current_tick {
                continue;
            }

            if position.tick_upper <= current_tick {
                // Position is below current price - all token1
                let sqrt_ratio_a = get_sqrt_ratio_at_tick(position.tick_lower);
                let sqrt_ratio_b = get_sqrt_ratio_at_tick(position.tick_upper);
                let amount1 =
                    get_amount1_delta(sqrt_ratio_a, sqrt_ratio_b, position.liquidity, true);
                total_amount1 += amount1;
            } else {
                // Position is active - token1 from lower tick to current price
                let sqrt_ratio_lower = get_sqrt_ratio_at_tick(position.tick_lower);
                let amount1 = get_amount1_delta(
                    sqrt_ratio_lower,
                    current_sqrt_price,
                    position.liquidity,
                    true,
                );
                total_amount1 += amount1;
            }
        }

        // 2. Add accumulated swap fees for token1
        let fee_growth_1 = self.state.fee_growth_global_1;
        if fee_growth_1 > U256::ZERO {
            let active_liquidity = self.get_active_liquidity();
            if active_liquidity > 0 {
                // Convert fee growth to actual token amount using FullMath
                if let Ok(total_fees_1) =
                    FullMath::mul_div(fee_growth_1, U256::from(active_liquidity), Q128)
                {
                    total_amount1 += total_fees_1;
                }
            }
        }

        // 4. Add protocol fees
        total_amount1 += self.state.protocol_fees_token1;

        total_amount1
    }

    /// Sets the global fee growth for both tokens.
    ///
    /// This is primarily used for testing to simulate specific fee growth scenarios.
    /// In production, fee growth is updated through swap operations.
    ///
    /// # Arguments
    /// * `fee_growth_global_0` - New global fee growth for token0
    /// * `fee_growth_global_1` - New global fee growth for token1
    pub fn set_fee_growth_global(&mut self, fee_growth_global_0: U256, fee_growth_global_1: U256) {
        self.state.fee_growth_global_0 = fee_growth_global_0;
        self.state.fee_growth_global_1 = fee_growth_global_1;
    }

    /// Returns the total number of events processed.
    #[must_use]
    pub fn get_total_events(&self) -> u64 {
        self.analytics.total_swaps
            + self.analytics.total_mints
            + self.analytics.total_burns
            + self.analytics.total_fee_collects
            + self.analytics.total_flashes
    }

    /// Enables progress reporting for pool profiler event processing.
    ///
    /// When enabled, the profiler will automatically track and log progress
    /// as events are processed through the `process()` method.
    pub fn enable_reporting(&mut self, from_block: u64, total_blocks: u64, update_interval: u64) {
        self.reporter = Some(BlockchainSyncReporter::new(
            BlockchainSyncReportItems::PoolProfiling,
            from_block,
            total_blocks,
            update_interval,
        ));
        self.last_reported_block = from_block;
    }

    /// Finalizes reporting and logs final statistics.
    ///
    /// Should be called after all events have been processed to output
    /// the final summary of the profiler bootstrap operation.
    pub fn finalize_reporting(&mut self) {
        if let Some(reporter) = &self.reporter {
            reporter.log_final_stats();
        }

        self.reporter = None;
    }
}

impl PoolProfiler {
    fn validate_swap_replay(
        &self,
        swap: &PoolSwap,
        swap_quote: &SwapQuote,
        location: PoolEventLocation,
    ) -> anyhow::Result<()> {
        let tick_mismatch = swap.tick != swap_quote.tick_after;
        let liquidity_mismatch = swap.liquidity != swap_quote.liquidity_after;
        let structural_mismatch = tick_mismatch || liquidity_mismatch;

        let anchoring_crossed_tick = if tick_mismatch {
            self.tick_map
                .get_all_ticks()
                .keys()
                .copied()
                .filter(|&tick| {
                    self.tick_map.is_tick_initialized(tick)
                        && (swap_quote.tick_after >= tick) != (swap.tick >= tick)
                })
                .min()
        } else {
            None
        };

        if structural_mismatch
            && (!swap_quote.crossed_ticks.is_empty() || anchoring_crossed_tick.is_some())
        {
            return Err(PoolProfilerError::SwapReplayMismatch {
                location,
                simulated_tick: swap_quote.tick_after,
                event_tick: swap.tick,
                simulated_liquidity: swap_quote.liquidity_after,
                event_liquidity: swap.liquidity,
                simulated_crossed_tick_count: swap_quote.crossed_ticks.len(),
                anchoring_crossed_tick,
            }
            .into());
        }

        Ok(())
    }

    fn apply_swap_event(&mut self, swap: &PoolSwap, swap_quote: &SwapQuote) {
        let tick_mismatch = swap.tick != swap_quote.tick_after;
        let liquidity_mismatch = swap.liquidity != swap_quote.liquidity_after;
        let sqrt_mismatch = swap.sqrt_price_x96 != swap_quote.sqrt_price_after_x96;
        self.apply_swap_quote(swap_quote);

        // Verify simulation against event data - correct with event values if mismatch detected
        if tick_mismatch {
            log::warn!(
                "Inconsistency in swap processing: Current tick mismatch: simulated {}, event {} on block {}",
                swap_quote.tick_after,
                swap.tick,
                swap.block
            );
        }

        if swap.tick != self.state.current_tick {
            self.state.current_tick = swap.tick;
        }

        if liquidity_mismatch {
            log::warn!(
                "Inconsistency in swap processing: Active liquidity mismatch: simulated {}, event {} on block {}",
                swap_quote.liquidity_after,
                swap.liquidity,
                swap.block
            );
        }

        if swap.liquidity != self.tick_map.liquidity {
            self.tick_map.liquidity = swap.liquidity;
        }

        if sqrt_mismatch {
            log::warn!(
                "Inconsistency in swap processing: Sqrt price mismatch: simulated {}, event {} on block {}",
                swap_quote.sqrt_price_after_x96,
                swap.sqrt_price_x96,
                swap.block
            );
        }

        if swap.sqrt_price_x96 != self.state.price_sqrt_ratio_x96 {
            self.state.price_sqrt_ratio_x96 = swap.sqrt_price_x96;
        }

        self.last_processed_event = Some(
            BlockPosition::new(
                swap.block,
                swap.transaction_hash.clone(),
                swap.transaction_index,
                swap.log_index,
            )
            .with_block_hash(swap.block_hash.clone()),
        );
        self.last_processed_ts = Some(swap.ts_event);
        self.update_reporter_if_enabled(swap.block);
        self.update_liquidity_analytics();
    }

    fn validate_position_update(
        &self,
        position_key: &str,
        tick_lower: i32,
        tick_upper: i32,
        liquidity_delta: i128,
    ) -> anyhow::Result<Option<u128>> {
        let current_tick = self.state.current_tick;

        // Only validate when burning (negative liquidity_delta)
        if liquidity_delta < 0 {
            let position_liquidity = self
                .positions
                .get(position_key)
                .map_or(0, |position| position.liquidity);
            let burn_amount = liquidity_delta.unsigned_abs();
            if position_liquidity < burn_amount {
                anyhow::bail!(
                    "Position liquidity {position_liquidity} is less than the requested burn amount of {burn_amount}"
                );
            }
        }

        // Pre-validate so an over/underflow error returns before mutating tick map
        // or position state.
        let new_active_liquidity = if tick_lower <= current_tick && current_tick < tick_upper {
            Some(try_liquidity_math_add(
                self.tick_map.liquidity,
                liquidity_delta,
            )?)
        } else {
            None
        };

        for tick_value in [tick_lower, tick_upper] {
            let liquidity_gross = self
                .tick_map
                .get_tick(tick_value)
                .map_or(0, |tick| tick.liquidity_gross);
            let liquidity_after = try_liquidity_math_add(liquidity_gross, liquidity_delta)?;
            if liquidity_after > self.tick_map.max_liquidity_per_tick {
                anyhow::bail!(
                    "Liquidity {liquidity_after} exceeds maximum per tick {} at tick {tick_value}",
                    self.tick_map.max_liquidity_per_tick,
                );
            }
        }

        Ok(new_active_liquidity)
    }
}

struct SwapSimulation<'a> {
    profiler: &'a PoolProfiler,
    amount_specified: I256,
    zero_for_one: bool,
    sqrt_price_limit_x96: U160,
    traverse_empty_ranges: bool,
    exact_input: bool,
    fee_tier: u32,
    fee_protocol: u8,
    fee_protocol_basis_points: Option<u32>,
    current_sqrt_price: U160,
    current_tick: i32,
    current_active_liquidity: u128,
    amount_specified_remaining: I256,
    amount_calculated: I256,
    protocol_fee: U256,
    lp_fee: U256,
    crossed_ticks: Vec<CrossedTick>,
    current_fee_growth_global: U256,
}

impl<'a> SwapSimulation<'a> {
    fn new(
        profiler: &'a PoolProfiler,
        amount_specified: I256,
        zero_for_one: bool,
        sqrt_price_limit_x96: U160,
        traverse_empty_ranges: bool,
    ) -> Self {
        let exact_input = amount_specified.is_positive();
        let fee_tier = profiler.pool.fee.expect("Pool fee should be initialized");
        Self {
            profiler,
            amount_specified,
            zero_for_one,
            sqrt_price_limit_x96,
            traverse_empty_ranges,
            exact_input,
            fee_tier,
            fee_protocol: profiler.state.uniswap_v3_fee_protocol(zero_for_one),
            fee_protocol_basis_points: profiler.state.fee_protocol_basis_points(zero_for_one),
            current_sqrt_price: profiler.state.price_sqrt_ratio_x96,
            current_tick: profiler.state.current_tick,
            current_active_liquidity: profiler.tick_map.liquidity,
            amount_specified_remaining: amount_specified,
            amount_calculated: I256::ZERO,
            protocol_fee: U256::ZERO,
            lp_fee: U256::ZERO,
            crossed_ticks: Vec::new(),
            current_fee_growth_global: if zero_for_one {
                profiler.state.fee_growth_global_0
            } else {
                profiler.state.fee_growth_global_1
            },
        }
    }

    fn run(mut self) -> anyhow::Result<SwapQuote> {
        while self.should_continue() {
            self.advance()?;
        }

        Ok(self.into_quote())
    }

    fn should_continue(&self) -> bool {
        // The replay clause keeps crossing empty ranges to the limit after the amount runs out
        (self.amount_specified_remaining != I256::ZERO
            || (self.traverse_empty_ranges && self.current_active_liquidity == 0))
            && (self.sqrt_price_limit_x96 != self.current_sqrt_price
                || (self.replays_exact_input() && self.amount_specified_remaining.is_positive()))
    }

    // A replayed swap's recorded input was consumed in full, so input left at the event
    // price is charged as fee even when that price equals the starting price.
    fn replays_exact_input(&self) -> bool {
        self.traverse_empty_ranges && self.exact_input
    }

    fn advance(&mut self) -> anyhow::Result<()> {
        let iteration_start = (
            self.current_sqrt_price,
            self.current_tick,
            self.amount_specified_remaining,
        );

        let sqrt_price_start_x96 = self.current_sqrt_price;

        let (mut tick_next, initialized) = self
            .profiler
            .tick_map
            .next_initialized_tick(self.current_tick, self.zero_for_one);

        // Make sure we do not overshoot MIN/MAX tick
        tick_next = tick_next.clamp(PoolTick::MIN_TICK, PoolTick::MAX_TICK);

        // Get the price for the next tick
        let sqrt_price_next = get_sqrt_ratio_at_tick(tick_next);

        // Compute values to swap to the target tick, price limit, or point where input/output amount is exhausted
        let sqrt_price_target = if (self.zero_for_one
            && sqrt_price_next < self.sqrt_price_limit_x96)
            || (!self.zero_for_one && sqrt_price_next > self.sqrt_price_limit_x96)
        {
            self.sqrt_price_limit_x96
        } else {
            sqrt_price_next
        };

        let mut swap_step_result = compute_swap_step(
            self.current_sqrt_price,
            sqrt_price_target,
            self.current_active_liquidity,
            self.amount_specified_remaining,
            self.fee_tier,
        )?;

        // Matches the on-chain step that ran out of input before its target; a step ending on
        // a tick boundary keeps its fee because the chain crosses first.
        if self.replays_exact_input()
            && swap_step_result.sqrt_ratio_next_x96 == self.sqrt_price_limit_x96
            && swap_step_result.sqrt_ratio_next_x96 != sqrt_price_next
        {
            swap_step_result.fee_amount =
                self.amount_specified_remaining.into_raw() - swap_step_result.amount_in;
        }

        // Update current price to the new price after this swap step (BEFORE amount updates, matching Solidity)
        self.current_sqrt_price = swap_step_result.sqrt_ratio_next_x96;

        self.update_amounts(&swap_step_result);
        // Accrue against pre-crossing liquidity; crossings record the updated fee growth
        self.accrue_fees(swap_step_result.fee_amount)?;
        self.advance_tick(
            tick_next,
            initialized,
            sqrt_price_next,
            sqrt_price_start_x96,
        )?;

        if (
            self.current_sqrt_price,
            self.current_tick,
            self.amount_specified_remaining,
        ) == iteration_start
        {
            anyhow::bail!(
                "Swap simulation made no progress at tick {} with sqrt price \
                 {} and remaining amount {}",
                self.current_tick,
                self.current_sqrt_price,
                self.amount_specified_remaining,
            );
        }

        Ok(())
    }

    fn update_amounts(&mut self, step: &SwapStepResult) {
        // Update amounts based on swap direction and type
        if self.exact_input {
            // For exact input swaps: subtract input amount and fees from remaining, subtract output from calculated
            self.amount_specified_remaining -=
                FullMath::truncate_to_i256(step.amount_in + step.fee_amount);
            self.amount_calculated -= FullMath::truncate_to_i256(step.amount_out);
        } else {
            // For exact output swaps: add output to remaining, add input and fees to calculated
            self.amount_specified_remaining += FullMath::truncate_to_i256(step.amount_out);
            self.amount_calculated += FullMath::truncate_to_i256(step.amount_in + step.fee_amount);
        }
    }

    fn accrue_fees(&mut self, fee_amount: U256) -> anyhow::Result<()> {
        // Calculate protocol fee if enabled
        let mut step_fee_amount = fee_amount;

        if self.fee_protocol > 0 || self.fee_protocol_basis_points.is_some() {
            let protocol_fee_delta = PoolProfiler::protocol_fee_delta(
                fee_amount,
                self.fee_protocol,
                self.fee_protocol_basis_points,
            )?;
            step_fee_amount -= protocol_fee_delta;
            self.protocol_fee += protocol_fee_delta;
        }

        // Accumulate LP fee (protocol fee is already deducted if it exists).
        self.lp_fee += step_fee_amount;

        // Update global fee tracker
        if self.current_active_liquidity > 0 {
            let fee_growth_delta = FullMath::mul_div(
                step_fee_amount,
                Q128,
                U256::from(self.current_active_liquidity),
            )?;
            self.current_fee_growth_global += fee_growth_delta;
        }

        Ok(())
    }

    fn advance_tick(
        &mut self,
        tick_next: i32,
        initialized: bool,
        sqrt_price_next: U160,
        sqrt_price_start_x96: U160,
    ) -> anyhow::Result<()> {
        // Shift tick if we reached the next price
        if self.current_sqrt_price == sqrt_price_next {
            // We have swapped all the way to the boundary of the next tick.
            // Time to handle crossing into the next tick, which may change liquidity.
            // If the tick is initialized, run the tick transition logic (liquidity changes, fee accumulators, etc.).
            if initialized {
                self.cross_tick(tick_next)?;
            }

            self.current_tick = if self.zero_for_one {
                tick_next - 1
            } else {
                tick_next
            };
        } else if self.current_sqrt_price != sqrt_price_start_x96 {
            // The price moved during this swap step, but didn't reach a tick boundary.
            // So, update the tick to match the new price.
            self.current_tick = get_tick_at_sqrt_ratio(self.current_sqrt_price);
        }

        Ok(())
    }

    fn cross_tick(&mut self, tick_next: i32) -> anyhow::Result<()> {
        self.crossed_ticks.push(CrossedTick::new(
            tick_next,
            self.zero_for_one,
            if self.zero_for_one {
                self.current_fee_growth_global
            } else {
                self.profiler.state.fee_growth_global_0
            },
            if self.zero_for_one {
                self.profiler.state.fee_growth_global_1
            } else {
                self.current_fee_growth_global
            },
        ));

        // Update local liquidity tracking when crossing ticks
        if let Some(tick_data) = self.profiler.tick_map.get_tick(tick_next) {
            let liquidity_net = tick_data.liquidity_net;
            self.current_active_liquidity = if self.zero_for_one {
                try_liquidity_math_add(self.current_active_liquidity, -liquidity_net)?
            } else {
                try_liquidity_math_add(self.current_active_liquidity, liquidity_net)?
            };
        }

        Ok(())
    }

    fn into_quote(self) -> SwapQuote {
        // Calculate final amounts
        let (amount0, amount1) = if self.zero_for_one == self.exact_input {
            (
                self.amount_specified - self.amount_specified_remaining,
                self.amount_calculated,
            )
        } else {
            (
                self.amount_calculated,
                self.amount_specified - self.amount_specified_remaining,
            )
        };

        SwapQuote::new(
            self.profiler.pool.instrument_id,
            amount0,
            amount1,
            self.profiler.state.price_sqrt_ratio_x96,
            self.current_sqrt_price,
            self.profiler.state.current_tick,
            self.current_tick,
            self.current_active_liquidity,
            self.current_fee_growth_global,
            self.lp_fee,
            self.protocol_fee,
            self.crossed_ticks,
        )
    }
}

fn initial_protocol_fee_basis_points(
    dex_type: DexType,
    pool_fee: Option<u32>,
) -> Option<(u32, u32)> {
    if dex_type != DexType::PancakeSwapV3 {
        return None;
    }

    let fee_protocol = match pool_fee {
        Some(100) => 3_300,
        Some(500) => 3_400,
        _ => 3_200,
    };

    Some((fee_protocol, fee_protocol))
}
