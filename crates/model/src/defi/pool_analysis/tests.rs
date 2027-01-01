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

use std::{
    ops::{Div, Mul},
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

use alloy_primitives::{Address, I256, U160, U256, address};
use nautilus_core::UnixNanos;
use rstest::{fixture, rstest};
use rust_decimal::Decimal;

use crate::defi::{
    Chain, DexType, Pool, PoolIdentifier, PoolLiquidityUpdate, PoolLiquidityUpdateType, PoolSwap,
    Token,
    data::{
        DexPoolData, PoolFeeCollect, PoolFeeProtocolCollect, PoolFeeProtocolUpdate, PoolFlash,
        block::BlockPosition,
    },
    pool_analysis::{
        compare::{PoolProfilerComparison, compare_pool_profiler, compare_pool_profiler_detailed},
        error::{PoolEventKind, PoolProfilerError},
        profiler::PoolProfiler,
        quote::SwapQuote,
        size_estimator::{estimate_max_size_for_impact, slippage_for_size_bps},
        snapshot::PoolSnapshot,
    },
    stubs::{arbitrum, uniswap_v3},
    tick_map::{
        full_math::{FullMath, Q128},
        liquidity_math::tick_spacing_to_max_liquidity_per_tick,
        sqrt_price_math::{
            decode_sqrt_price_x96_to_price_tokens_adjusted, encode_sqrt_ratio_x96,
            expand_to_18_decimals, get_amounts_for_liquidity,
        },
        tick::PoolTick,
        tick_math::{
            MAX_SQRT_RATIO, MIN_SQRT_RATIO, get_sqrt_ratio_at_tick, get_tick_at_sqrt_ratio,
        },
    },
};

// Global counter for log indices to ensure each test event has a unique position
static LOG_INDEX_COUNTER: AtomicU32 = AtomicU32::new(0);

/// Gets the next log index for test events
fn next_log_index() -> u32 {
    LOG_INDEX_COUNTER.fetch_add(1, Ordering::SeqCst)
}

const TICK_SPACING: i32 = 60;

fn sqrt_price_x98() -> U160 {
    encode_sqrt_ratio_x96(1, 10)
}

/// Builds a test pool definition for Uniswap V3 scenarios.
///
/// # Panics
///
/// Panics if chain metadata or initial parameters are invalid for pool creation.
#[must_use]
pub fn pool_definition(
    fee: Option<u32>,
    tick_spacing: Option<i32>,
    initial_sqrt_price_x96: Option<U160>,
) -> Pool {
    let arbitrum = arbitrum();
    let dex = uniswap_v3();

    let weth = Token::new(
        Arc::clone(&arbitrum),
        address!("0x37a645648dF29205C6261289983FB04ECD70b4B3"),
        "Wrapped Ether".to_string(),
        "WETH".to_string(),
        18,
    );

    let coin_anime = Token::new(
        arbitrum,
        address!("0x37a645648dF29205C6261289983FB04ECD70b4B3"),
        "Animecoin".to_string(),
        "ANIME".to_string(),
        18,
    );

    let pool_address = address!("0xBBf3209130dF7d19356d72Eb8a193e2D9Ec5c234");

    let mut pool = Pool::new(
        Arc::new(Chain::from_chain_id(42161).unwrap().clone()), // Arbitrum,
        dex,
        pool_address,
        PoolIdentifier::from_address(pool_address),
        0,
        coin_anime,
        weth,
        Some(fee.unwrap_or(3000)),
        Some(tick_spacing.unwrap_or(TICK_SPACING) as u32),
        UnixNanos::default(),
    );

    let initial_sqrt_price = initial_sqrt_price_x96.unwrap_or(sqrt_price_x98());
    pool.initialize(
        initial_sqrt_price,
        get_tick_at_sqrt_ratio(initial_sqrt_price),
    );
    pool
}

fn pancakeswap_pool_definition(
    fee: Option<u32>,
    tick_spacing: Option<i32>,
    initial_sqrt_price_x96: Option<U160>,
) -> Pool {
    let mut pool = pool_definition(fee, tick_spacing, initial_sqrt_price_x96);
    Arc::make_mut(&mut pool.dex).name = DexType::PancakeSwapV3;
    pool
}

fn create_mint_event(
    owner: Address,
    ticker_lower: i32,
    ticker_upper: i32,
    liquidity: u128,
) -> PoolLiquidityUpdate {
    let pool_definition = pool_definition(None, None, None);
    let (amount0, amount1) = get_amounts_for_liquidity(
        sqrt_price_x98(),
        ticker_lower,
        ticker_upper,
        liquidity,
        true,
    );

    PoolLiquidityUpdate::new(
        arbitrum(),
        uniswap_v3(),
        pool_definition.instrument_id,
        pool_definition.pool_identifier,
        PoolLiquidityUpdateType::Mint,
        100_000,
        "0x1aa3506e78dd6e7e53986fa310c7ef1b7825042e19693c04eb56b2404067407b".to_string(),
        0,
        next_log_index(),
        None,
        owner,
        liquidity,
        amount0,
        amount1,
        ticker_lower,
        ticker_upper,
        UnixNanos::default(),
        UnixNanos::default(),
    )
}

fn create_burn_event(
    owner: Address,
    ticker_lower: i32,
    ticker_upper: i32,
    liquidity: u128,
) -> PoolLiquidityUpdate {
    let pool_definition = pool_definition(None, None, None);
    let (amount0, amount1) = get_amounts_for_liquidity(
        sqrt_price_x98(),
        ticker_lower,
        ticker_upper,
        liquidity,
        false,
    );

    PoolLiquidityUpdate::new(
        arbitrum(),
        uniswap_v3(),
        pool_definition.instrument_id,
        pool_definition.pool_identifier,
        PoolLiquidityUpdateType::Burn,
        100_000,
        "0x1aa3506e78dd6e7e53986fa310c7ef1b7825042e19693c04eb56b2404067407b".to_string(),
        0,
        next_log_index(),
        None,
        owner,
        liquidity,
        amount0,
        amount1,
        ticker_lower,
        ticker_upper,
        UnixNanos::default(),
        UnixNanos::default(),
    )
}

fn create_collect_event(
    ticker_lower: i32,
    ticker_upper: i32,
    amount0: u128,
    amount1: u128,
) -> PoolFeeCollect {
    let pool_definition = pool_definition(None, None, None);

    PoolFeeCollect::new(
        arbitrum(),
        uniswap_v3(),
        pool_definition.instrument_id,
        pool_definition.pool_identifier,
        100_000,
        "0x1aa3506e78dd6e7e53986fa310c7ef1b7825042e19693c04eb56b2404067407b".to_string(),
        0,
        next_log_index(),
        lp_address(),
        amount0,
        amount1,
        ticker_lower,
        ticker_upper,
        UnixNanos::default(),
        UnixNanos::default(),
    )
}

fn create_fee_protocol_update(
    fee_protocol0_new: u32,
    fee_protocol1_new: u32,
) -> PoolFeeProtocolUpdate {
    let pool_definition = pool_definition(None, None, None);

    PoolFeeProtocolUpdate::new(
        arbitrum(),
        uniswap_v3(),
        pool_definition.instrument_id,
        pool_definition.pool_identifier,
        100_000,
        "0x1aa3506e78dd6e7e53986fa310c7ef1b7825042e19693c04eb56b2404067407b".to_string(),
        0,
        next_log_index(),
        fee_protocol0_new,
        fee_protocol1_new,
        UnixNanos::default(),
        UnixNanos::default(),
    )
}

fn create_pancakeswap_fee_protocol_update(
    fee_protocol0_new: u32,
    fee_protocol1_new: u32,
) -> PoolFeeProtocolUpdate {
    let mut update = create_fee_protocol_update(fee_protocol0_new, fee_protocol1_new);
    Arc::make_mut(&mut update.dex).name = DexType::PancakeSwapV3;
    update
}

fn create_flash_event(paid0: U256, paid1: U256) -> PoolFlash {
    let pool_definition = pool_definition(None, None, None);

    PoolFlash::new(
        arbitrum(),
        uniswap_v3(),
        pool_definition.instrument_id,
        pool_definition.pool_identifier,
        100_000,
        "0x1aa3506e78dd6e7e53986fa310c7ef1b7825042e19693c04eb56b2404067407b".to_string(),
        0,
        next_log_index(),
        UnixNanos::default(),
        UnixNanos::default(),
        user_address(),
        user_address(),
        U256::ZERO, // amount0 borrowed (not used by fee-split state update)
        U256::ZERO, // amount1 borrowed
        paid0,
        paid1,
    )
}

fn create_fee_protocol_collect(amount0: u128, amount1: u128) -> PoolFeeProtocolCollect {
    let pool_definition = pool_definition(None, None, None);

    PoolFeeProtocolCollect::new(
        arbitrum(),
        uniswap_v3(),
        pool_definition.instrument_id,
        pool_definition.pool_identifier,
        100_000,
        "0x1aa3506e78dd6e7e53986fa310c7ef1b7825042e19693c04eb56b2404067407b".to_string(),
        0,
        next_log_index(),
        user_address(),
        other_address(),
        amount0,
        amount1,
        UnixNanos::default(),
        UnixNanos::default(),
    )
}

fn create_block_position() -> BlockPosition {
    BlockPosition::new(
        100_000,
        "0x1aa3506e78dd6e7e53986fa310c7ef1b7825042e19693c04eb56b2404067407b".to_string(),
        0,
        next_log_index(),
    )
}

fn lp_address() -> Address {
    address!("0x5E325eDA8064b456f4781070C0738d849c824258")
}

fn user_address() -> Address {
    address!("0x1aa3506e78dd6e7e53986fa310c7ef1b7825042e")
}

fn other_address() -> Address {
    address!("0x742d35Cc6634C0532925a3b844Bc9e7595f0bEb0")
}

#[fixture]
fn profiler() -> PoolProfiler {
    let pool_definition = pool_definition(None, None, None);
    let mut profiler = PoolProfiler::new(Arc::new(pool_definition));
    profiler.initialize(sqrt_price_x98()).unwrap();
    profiler
}

#[rstest]
fn test_initial_state() {
    let pool_definition = pool_definition(None, None, None);
    let profiler = PoolProfiler::new(Arc::new(pool_definition));
    let max_liquidity = tick_spacing_to_max_liquidity_per_tick(60);
    assert_eq!(profiler.state.price_sqrt_ratio_x96, U160::ZERO);
    assert_eq!(profiler.state.current_tick, 0);
    assert_eq!(profiler.tick_map.active_tick_count(), 0);
    assert_eq!(profiler.pool.tick_spacing.unwrap(), 60);
    assert_eq!(profiler.tick_map.max_liquidity_per_tick, max_liquidity);
}

#[rstest]
fn test_initialize_success(profiler: PoolProfiler) {
    assert_eq!(profiler.state.price_sqrt_ratio_x96, sqrt_price_x98());
    assert_eq!(
        profiler.state.current_tick,
        get_tick_at_sqrt_ratio(sqrt_price_x98())
    );
}

#[rstest]
fn test_initialize_already_initialized(mut profiler: PoolProfiler) {
    use crate::defi::pool_analysis::error::PoolProfilerError;

    let expected_instrument_id = profiler.pool.instrument_id;
    let expected_pool_identifier = profiler.pool.pool_identifier;
    let price_sqrt_ratio = U160::from_str("511495728837967332084595714").unwrap();

    let err = profiler.initialize(price_sqrt_ratio).unwrap_err();
    match err {
        PoolProfilerError::AlreadyInitialized {
            instrument_id,
            pool_identifier,
        } => {
            assert_eq!(instrument_id, expected_instrument_id);
            assert_eq!(pool_identifier, expected_pool_identifier);
        }
        other => panic!("expected AlreadyInitialized, was {other:?}"),
    }
}

#[rstest]
#[should_panic(expected = "Sqrt price out of bounds")]
fn test_if_starting_price_is_too_low() {
    let pool_definition = pool_definition(None, None, None);
    let mut profiler = PoolProfiler::new(Arc::new(pool_definition));
    let price_sqrt_ratio = U160::from_str("1").unwrap();
    profiler.initialize(price_sqrt_ratio).unwrap();
}

#[rstest]
fn test_initialize_returns_initial_tick_mismatch() {
    use crate::defi::pool_analysis::error::PoolProfilerError;

    // Pool fixture stores initial_tick derived from sqrt_price_x98.
    let pool_definition = pool_definition(None, None, None);
    let expected_initial_tick = pool_definition.initial_tick.unwrap();
    let expected_instrument_id = pool_definition.instrument_id;
    let expected_pool_identifier = pool_definition.pool_identifier;
    let mut profiler = PoolProfiler::new(Arc::new(pool_definition));

    // Initialize with a 1:1 sqrt price (tick 0), which disagrees with the pool's
    // stored initial_tick derived from sqrt_price_x98.
    let mismatched_sqrt_price = encode_sqrt_ratio_x96(1, 1);
    let expected_calculated_tick = get_tick_at_sqrt_ratio(mismatched_sqrt_price);
    assert_ne!(expected_initial_tick, expected_calculated_tick);

    let err = profiler.initialize(mismatched_sqrt_price).unwrap_err();
    match err {
        PoolProfilerError::InitialTickMismatch {
            instrument_id,
            pool_identifier,
            initial_tick,
            calculated_tick,
        } => {
            assert_eq!(instrument_id, expected_instrument_id);
            assert_eq!(pool_identifier, expected_pool_identifier);
            assert_eq!(initial_tick, expected_initial_tick);
            assert_eq!(calculated_tick, expected_calculated_tick);
        }
        other => panic!("expected InitialTickMismatch, was {other:?}"),
    }

    assert!(!profiler.is_initialized);
}

#[rstest]
fn test_process_mint_with_fail_if_pool_not_initialized() {
    use crate::defi::pool_analysis::error::{PoolEventKind, PoolProfilerError};

    let pool_definition = pool_definition(None, None, None);
    let expected_instrument_id = pool_definition.instrument_id;
    let expected_pool_identifier = pool_definition.pool_identifier;
    let mut profiler = PoolProfiler::new(Arc::new(pool_definition));
    let tick_spacing = profiler.pool.tick_spacing.unwrap();
    let mint_event = create_mint_event(
        lp_address(),
        tick_spacing as i32,
        (tick_spacing * 2) as i32,
        1,
    );

    let err = profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap_err();
    let profiler_err = err
        .downcast_ref::<PoolProfilerError>()
        .expect("expected PoolProfilerError");

    match profiler_err {
        PoolProfilerError::NotInitialized {
            instrument_id,
            pool_identifier,
            event_kind,
        } => {
            assert_eq!(*instrument_id, expected_instrument_id);
            assert_eq!(*pool_identifier, expected_pool_identifier);
            assert_eq!(*event_kind, PoolEventKind::Mint);
        }
        other => panic!("expected NotInitialized, was {other:?}"),
    }
}

#[rstest]
fn test_if_pool_process_fails_if_tick_lower_is_greater_than_tick_upper(mut profiler: PoolProfiler) {
    let mint_event = create_mint_event(lp_address(), 2, 1, 1);
    let result = profiler.process(&DexPoolData::LiquidityUpdate(mint_event));
    assert!(result.is_err_and(|e| e.to_string() == "Invalid tick range: 2 >= 1"));
}

#[rstest]
fn test_if_pool_process_fails_if_tick_are_not_multiple_of_tick_spacing(mut profiler: PoolProfiler) {
    // Create mint event with tick 1 and 2 (which are not multiple of tick spacing which is 60)
    let mint_event = create_mint_event(lp_address(), 1, 2, 1);
    let result = profiler.process(&DexPoolData::LiquidityUpdate(mint_event));
    assert!(result.is_err());
    assert_eq!(
        result.err().unwrap().to_string(),
        "Ticks 1 and 2 must be multiples of the tick spacing"
    );
}

#[rstest]
fn test_if_pool_process_fails_if_outside_tick_bounds(mut profiler: PoolProfiler) {
    let tick_spacing = profiler.pool.tick_spacing.unwrap() as i32;

    // Find the first tick above MAX_TICK that's a multiple of tick_spacing
    let invalid_tick_lower = ((PoolTick::MAX_TICK / tick_spacing) + 1) * tick_spacing;
    let invalid_tick_upper = invalid_tick_lower + tick_spacing;

    // Create mint event manually to avoid calling get_amounts_for_liquidity with invalid ticks
    let pool_definition = pool_definition(None, None, None);

    let mint_event = PoolLiquidityUpdate::new(
        arbitrum(),
        uniswap_v3(),
        pool_definition.instrument_id,
        pool_definition.pool_identifier,
        PoolLiquidityUpdateType::Mint,
        100_000,
        "0x1aa3506e78dd6e7e53986fa310c7ef1b7825042e19693c04eb56b2404067407b".to_string(),
        0,
        1,
        None,
        lp_address(),
        10000,
        U256::from(1000),
        U256::from(1000),
        invalid_tick_lower,
        invalid_tick_upper,
        UnixNanos::default(),
        UnixNanos::default(),
    );

    let result = profiler.process(&DexPoolData::LiquidityUpdate(mint_event));
    assert!(result.is_err());
    assert_eq!(
        result.err().unwrap().to_string(),
        format!("Invalid tick bounds for {invalid_tick_lower} and {invalid_tick_upper}").as_str(),
    );
}

#[rstest]
#[case::same_position(-60, 60, lp_address(), -60)]
#[case::lower_boundary(-60, 120, user_address(), -60)]
#[case::upper_boundary(-120, 60, user_address(), 60)]
fn test_execute_mint_exceeds_tick_limit_leaves_state_unchanged(
    #[case] lower: i32,
    #[case] upper: i32,
    #[case] owner: Address,
    #[case] full_tick: i32,
) {
    let price = encode_sqrt_ratio_x96(1, 1);
    let pool = Arc::new(pool_definition(Some(3000), Some(60), Some(price)));
    let mut profiler = PoolProfiler::new(pool);
    profiler.initialize(price).unwrap();
    let max_liquidity = profiler.tick_map.max_liquidity_per_tick;
    profiler
        .execute_mint(
            lp_address(),
            create_block_position(),
            -60,
            60,
            max_liquidity,
        )
        .unwrap();
    let before = profiler.clone();

    let e = profiler
        .execute_mint(owner, create_block_position(), lower, upper, 1)
        .unwrap_err();

    assert_eq!(
        e.to_string(),
        format!(
            "Liquidity {} exceeds maximum per tick {max_liquidity} at tick {full_tick}",
            max_liquidity + 1,
        )
    );
    assert_profiler_unchanged(&profiler, &before);
}

#[rstest]
fn test_execute_mint_equivalence() {
    let pool_definition = pool_definition(None, None, None);
    // Create two identical profilers
    let mut profiler1 = PoolProfiler::new(Arc::new(pool_definition.clone()));
    let mut profiler2 = PoolProfiler::new(Arc::new(pool_definition));

    profiler1.initialize(sqrt_price_x98()).unwrap();
    profiler2.initialize(sqrt_price_x98()).unwrap();

    let tick_lower = -240;
    let tick_upper = 0;
    let liquidity = 10000_u128;
    let recipient = lp_address();
    let block = create_block_position();

    // Method 1: Use process_mint with a created event
    let mint_event = create_mint_event(lp_address(), tick_lower, tick_upper, liquidity);
    profiler1
        .process(&DexPoolData::LiquidityUpdate(mint_event.clone()))
        .unwrap();

    // Method 2: Use execute_mint to create and apply the event
    let executed_event = profiler2
        .execute_mint(recipient, block, tick_lower, tick_upper, liquidity)
        .unwrap();

    // Verify events are equivalent (amounts might differ due to calculation timing)
    assert_eq!(executed_event.kind, mint_event.kind);
    assert_eq!(executed_event.owner, mint_event.owner);
    assert_eq!(
        executed_event.position_liquidity,
        mint_event.position_liquidity
    );
    assert_eq!(executed_event.tick_lower, mint_event.tick_lower);
    assert_eq!(executed_event.tick_upper, mint_event.tick_upper);

    // Verify profiler states are identical
    assert_eq!(profiler1.state.current_tick, profiler2.state.current_tick);
    assert_eq!(
        profiler1.state.price_sqrt_ratio_x96,
        profiler2.state.price_sqrt_ratio_x96
    );
    assert_eq!(
        profiler1.get_active_tick_count(),
        profiler2.get_active_tick_count()
    );
    assert_eq!(
        profiler1.get_total_active_positions(),
        profiler2.get_total_active_positions()
    );
    assert_eq!(
        profiler1.get_total_inactive_positions(),
        profiler2.get_total_inactive_positions()
    );
    assert_eq!(
        profiler1.analytics.total_amount0_deposited,
        profiler2.analytics.total_amount0_deposited
    );
    assert_eq!(
        profiler1.analytics.total_amount1_deposited,
        profiler2.analytics.total_amount1_deposited
    );

    // Verify position states
    let pos1 = profiler1
        .get_position(&recipient, tick_lower, tick_upper)
        .expect("Position should exist");
    let pos2 = profiler2
        .get_position(&recipient, tick_lower, tick_upper)
        .expect("Position should exist");

    assert_eq!(pos1.liquidity, pos2.liquidity);
    assert_eq!(pos1.tick_lower, pos2.tick_lower);
    assert_eq!(pos1.tick_upper, pos2.tick_upper);
    assert_eq!(pos1.total_amount0_deposited, pos2.total_amount0_deposited);
    assert_eq!(pos1.total_amount1_deposited, pos2.total_amount1_deposited);
    assert_eq!(pos1.tokens_owed_0, pos2.tokens_owed_0);
    assert_eq!(pos1.tokens_owed_1, pos2.tokens_owed_1);

    // Verify tick states
    let mut tick_values1 = profiler1.get_active_tick_values();
    let mut tick_values2 = profiler2.get_active_tick_values();
    tick_values1.sort_unstable();
    tick_values2.sort_unstable();
    assert_eq!(tick_values1, tick_values2);

    // Verify individual tick states
    for tick_value in tick_values1 {
        let tick1 = profiler1.get_tick(tick_value).expect("Tick should exist");
        let tick2 = profiler2.get_tick(tick_value).expect("Tick should exist");
        assert_eq!(tick1.liquidity_gross, tick2.liquidity_gross);
        assert_eq!(tick1.liquidity_net, tick2.liquidity_net);
        assert_eq!(tick1.is_active(), tick2.is_active());
    }
}

#[rstest]
fn test_execute_burn_equivalence() {
    let pool_definition = pool_definition(None, None, None);
    // Create two identical profilers and set up initial mint
    let mut profiler1 = PoolProfiler::new(Arc::new(pool_definition.clone()));
    let mut profiler2 = PoolProfiler::new(Arc::new(pool_definition));

    profiler1.initialize(sqrt_price_x98()).unwrap();
    profiler2.initialize(sqrt_price_x98()).unwrap();

    let tick_lower = -240;
    let tick_upper = 0;
    let initial_liquidity = 20000_u128;
    let burn_liquidity = 10000_u128;
    let recipient = lp_address();
    let block = create_block_position();

    // Set up initial mint in both profilers
    let initial_mint = create_mint_event(lp_address(), tick_lower, tick_upper, initial_liquidity);
    profiler1
        .process(&DexPoolData::LiquidityUpdate(initial_mint.clone()))
        .unwrap();
    profiler2
        .process(&DexPoolData::LiquidityUpdate(initial_mint))
        .unwrap();

    // Method 1: Use process_burn with a created event
    let burn_event = create_burn_event(lp_address(), tick_lower, tick_upper, burn_liquidity);
    profiler1
        .process(&DexPoolData::LiquidityUpdate(burn_event.clone()))
        .unwrap();

    // Method 2: Use execute_burn to create and apply the event
    let executed_event = profiler2
        .execute_burn(recipient, block, tick_lower, tick_upper, burn_liquidity)
        .unwrap();

    // Verify events are equivalent
    assert_eq!(executed_event.kind, burn_event.kind);
    assert_eq!(executed_event.owner, burn_event.owner);
    assert_eq!(
        executed_event.position_liquidity,
        burn_event.position_liquidity
    );
    assert_eq!(executed_event.tick_lower, burn_event.tick_lower);
    assert_eq!(executed_event.tick_upper, burn_event.tick_upper);

    // Verify profiler states are identical
    assert_eq!(profiler1.state.current_tick, profiler2.state.current_tick);
    assert_eq!(
        profiler1.state.price_sqrt_ratio_x96,
        profiler2.state.price_sqrt_ratio_x96
    );
    assert_eq!(
        profiler1.get_active_tick_count(),
        profiler2.get_active_tick_count()
    );
    assert_eq!(
        profiler1.get_total_active_positions(),
        profiler2.get_total_active_positions()
    );
    assert_eq!(
        profiler1.get_total_inactive_positions(),
        profiler2.get_total_inactive_positions()
    );
    assert_eq!(
        profiler1.analytics.total_amount0_deposited,
        profiler2.analytics.total_amount0_deposited
    );
    assert_eq!(
        profiler1.analytics.total_amount1_deposited,
        profiler2.analytics.total_amount1_deposited
    );
    assert_eq!(
        profiler1.analytics.total_amount0_collected,
        profiler2.analytics.total_amount0_collected
    );
    assert_eq!(
        profiler1.analytics.total_amount1_collected,
        profiler2.analytics.total_amount1_collected
    );

    // Verify position states
    let pos1 = profiler1
        .get_position(&recipient, tick_lower, tick_upper)
        .expect("Position should exist");
    let pos2 = profiler2
        .get_position(&recipient, tick_lower, tick_upper)
        .expect("Position should exist");

    assert_eq!(pos1.liquidity, pos2.liquidity);
    assert_eq!(pos1.tick_lower, pos2.tick_lower);
    assert_eq!(pos1.tick_upper, pos2.tick_upper);
    assert_eq!(pos1.total_amount0_deposited, pos2.total_amount0_deposited);
    assert_eq!(pos1.total_amount1_deposited, pos2.total_amount1_deposited);
    assert_eq!(pos1.tokens_owed_0, pos2.tokens_owed_0);
    assert_eq!(pos1.tokens_owed_1, pos2.tokens_owed_1);

    // Verify tick states
    let mut tick_values1 = profiler1.get_active_tick_values();
    let mut tick_values2 = profiler2.get_active_tick_values();
    tick_values1.sort_unstable();
    tick_values2.sort_unstable();
    assert_eq!(tick_values1, tick_values2);

    // Verify individual tick states
    for tick_value in tick_values1 {
        if let (Some(tick1), Some(tick2)) = (
            profiler1.get_tick(tick_value),
            profiler2.get_tick(tick_value),
        ) {
            assert_eq!(tick1.liquidity_gross, tick2.liquidity_gross);
            assert_eq!(tick1.liquidity_net, tick2.liquidity_net);
            assert_eq!(tick1.is_active(), tick2.is_active());
        }
    }
}

#[rstest]
fn test_execute_swap_equivalence() {
    let pool_definition = pool_definition(None, None, None);
    let pool_identifier = pool_definition.pool_identifier;
    // Create two identical profilers
    let mut profiler1 = PoolProfiler::new(Arc::new(pool_definition.clone()));
    let mut profiler2 = PoolProfiler::new(Arc::new(pool_definition));

    profiler1.initialize(sqrt_price_x98()).unwrap();
    profiler2.initialize(sqrt_price_x98()).unwrap();

    // Set up initial liquidity in both profilers
    let min_tick = PoolTick::get_min_tick(TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(TICK_SPACING);
    let initial_liquidity = 10000_u128;
    let mint_event = create_mint_event(lp_address(), min_tick, max_tick, initial_liquidity);

    profiler1
        .process(&DexPoolData::LiquidityUpdate(mint_event.clone()))
        .unwrap();
    profiler2
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    // Parameters for the swap
    let amount0_in = U256::from(1000_u32);

    // Method 1: Use swap quoting to create a swap quote and then apply it
    let swap_quote = profiler1.swap_exact_in(amount0_in, true, None).unwrap();
    let swap_event = swap_quote.to_swap_event(
        arbitrum(),
        uniswap_v3(),
        pool_identifier,
        create_block_position(),
        UnixNanos::default(),
        UnixNanos::default(),
        user_address(),
        user_address(),
    );
    profiler1.apply_swap_quote(&swap_quote);

    // Method 2: Use process_swap with the created swap event
    profiler2.process(&DexPoolData::Swap(swap_event)).unwrap();

    // Verify profiler states are equivalent
    assert_eq!(profiler1.state.current_tick, profiler2.state.current_tick);
    assert_eq!(
        profiler1.state.price_sqrt_ratio_x96,
        profiler2.state.price_sqrt_ratio_x96
    );
    assert_eq!(
        profiler1.get_active_tick_count(),
        profiler2.get_active_tick_count()
    );
    assert_eq!(
        profiler1.get_active_liquidity(),
        profiler2.get_active_liquidity()
    );

    // Verify tick states match
    let mut tick_values1 = profiler1.get_active_tick_values();
    let mut tick_values2 = profiler2.get_active_tick_values();
    tick_values1.sort_unstable();
    tick_values2.sort_unstable();
    assert_eq!(tick_values1, tick_values2);

    // Verify individual tick states
    for tick_value in tick_values1 {
        let tick1 = profiler1.get_tick(tick_value).expect("Tick should exist");
        let tick2 = profiler2.get_tick(tick_value).expect("Tick should exist");
        assert_eq!(tick1.liquidity_gross, tick2.liquidity_gross);
        assert_eq!(tick1.liquidity_net, tick2.liquidity_net);
        assert_eq!(tick1.is_active(), tick2.is_active());
    }

    // Note: Fee growth tracking might differ slightly due to approximation in process_swap
    // but the core state (tick, price, liquidity) should be identical
}

#[rstest]
fn test_process_swap_snaps_sqrt_price_to_event() {
    let pool_definition = pool_definition(None, None, None);
    let pool_identifier = pool_definition.pool_identifier;
    let mut profiler = PoolProfiler::new(Arc::new(pool_definition));

    profiler.initialize(sqrt_price_x98()).unwrap();

    let min_tick = PoolTick::get_min_tick(TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(TICK_SPACING);
    let mint_event = create_mint_event(lp_address(), min_tick, max_tick, 10000);
    profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    let swap_quote = profiler
        .swap_exact_in(U256::from(1000_u32), true, None)
        .unwrap();
    let mut swap_event = swap_quote.to_swap_event(
        arbitrum(),
        uniswap_v3(),
        pool_identifier,
        create_block_position(),
        UnixNanos::default(),
        UnixNanos::default(),
        user_address(),
        user_address(),
    );
    let event_sqrt_price = swap_event.sqrt_price_x96 - U160::from(1_u8);
    assert_eq!(get_tick_at_sqrt_ratio(event_sqrt_price), swap_event.tick);

    swap_event.sqrt_price_x96 = event_sqrt_price;
    let zero_for_one = swap_event.amount0.is_positive();
    let amount_specified = if zero_for_one {
        swap_event.amount0
    } else {
        swap_event.amount1
    };

    let simulated_quote = profiler
        .simulate_swap_through_ticks(amount_specified, zero_for_one, event_sqrt_price, true)
        .unwrap();
    assert_ne!(simulated_quote.sqrt_price_after_x96, event_sqrt_price);
    assert_eq!(simulated_quote.tick_after, swap_event.tick);
    assert_eq!(simulated_quote.liquidity_after, swap_event.liquidity);

    profiler.process(&DexPoolData::Swap(swap_event)).unwrap();

    assert_eq!(profiler.state.price_sqrt_ratio_x96, event_sqrt_price);
}

#[rstest]
fn test_process_swap_mismatch_does_not_mutate_simulated_crossed_tick() {
    let mut actual_profiler = uni_pool_profiler();
    actual_profiler
        .process(&DexPoolData::FeeProtocolUpdate(create_fee_protocol_update(
            6, 0,
        )))
        .unwrap();

    let mut drifted_profiler = actual_profiler.clone();
    let pool_identifier = actual_profiler.pool.pool_identifier;
    let stale_upper_tick = -23040;
    let stale_lower_tick = PoolTick::get_min_tick(TICK_SPACING);

    drifted_profiler
        .process(&DexPoolData::LiquidityUpdate(create_mint_event(
            lp_address(),
            stale_lower_tick,
            stale_upper_tick,
            50_000,
        )))
        .unwrap();

    let swap_quote = actual_profiler
        .swap_exact_in(U256::from(expand_to_18_decimals(1)), true, None)
        .unwrap();
    assert!(swap_quote.crossed_ticks.is_empty());
    assert!(swap_quote.tick_after < stale_upper_tick);

    let swap_event = swap_quote.to_swap_event(
        arbitrum(),
        uniswap_v3(),
        pool_identifier,
        create_block_position(),
        UnixNanos::default(),
        UnixNanos::default(),
        user_address(),
        user_address(),
    );
    let amount_specified = swap_event.amount0;
    let drifted_quote = drifted_profiler
        .simulate_swap_through_ticks(amount_specified, true, swap_event.sqrt_price_x96, true)
        .unwrap();
    assert!(
        drifted_quote
            .crossed_ticks
            .iter()
            .any(|crossed| crossed.tick == stale_upper_tick)
    );
    assert_ne!(drifted_quote.liquidity_after, swap_event.liquidity);

    // Replay drift must fail before changing the tick partition or fee accounting
    let before = drifted_profiler.clone();
    let e = drifted_profiler
        .process(&DexPoolData::Swap(swap_event.clone()))
        .unwrap_err();
    assert_swap_replay_error(&e, &before, &swap_event, &drifted_quote);
    assert_profiler_unchanged(&drifted_profiler, &before);
}

fn assert_profiler_unchanged(actual: &PoolProfiler, before: &PoolProfiler) {
    assert_eq!(actual.state, before.state);
    assert_eq!(actual.analytics, before.analytics);
    assert_eq!(actual.tick_map.liquidity, before.tick_map.liquidity);
    assert_eq!(
        actual.tick_map.get_all_ticks(),
        before.tick_map.get_all_ticks()
    );
    let mut actual_ticks = actual.get_active_tick_values();
    let mut before_ticks = before.get_active_tick_values();
    actual_ticks.sort_unstable();
    before_ticks.sort_unstable();
    assert_eq!(actual_ticks, before_ticks);

    for (owner, lower, upper) in before.get_all_position_keys() {
        assert_eq!(
            actual.get_position(&owner, lower, upper),
            before.get_position(&owner, lower, upper)
        );
    }

    assert_eq!(
        actual.get_all_positions().len(),
        before.get_all_positions().len()
    );
    assert_eq!(actual.last_processed_event, before.last_processed_event);
    assert_eq!(actual.last_processed_ts, before.last_processed_ts);
    assert_eq!(actual.is_initialized, before.is_initialized);
}

#[rstest]
#[case::upward(0, "10", Some(60), false, true)]
#[case::upward_beyond(0, "10", Some(120), false, true)]
#[case::downward(0, "10", Some(-61), false, true)]
#[case::downward_endpoint(60, "1", Some(59), false, true)]
#[case::lower_endpoint(0, "10", Some(-60), false, false)]
#[case::same_partition(0, "10", Some(30), false, false)]
#[case::liquidity_only(0, "10", None, true, false)]
fn test_process_swap_anchor_partition(
    #[case] initial_tick: i32,
    #[case] amount: &str,
    #[case] event_tick: Option<i32>,
    #[case] liquidity_mismatch: bool,
    #[case] reject: bool,
) {
    let price = get_sqrt_ratio_at_tick(initial_tick);
    let mut profiler = PoolProfiler::new(Arc::new(pool_definition(None, None, Some(price))));
    profiler.initialize(price).unwrap();
    for (lower, upper) in [(-120, -60), (-60, 60), (60, 120)] {
        profiler
            .process_mint(&create_mint_event(lp_address(), lower, upper, 100_000))
            .unwrap();
    }

    assert_eq!(profiler.get_tick(-60).unwrap().liquidity_net, 0);
    assert_eq!(profiler.get_tick(60).unwrap().liquidity_net, 0);
    profiler.tick_map.get_tick_or_init(15);

    let quote = profiler
        .simulate_swap_through_ticks(
            I256::from_str(amount).unwrap(),
            false,
            get_sqrt_ratio_at_tick(initial_tick + 30),
            true,
        )
        .unwrap();
    assert!(quote.crossed_ticks.is_empty());
    assert!((initial_tick..initial_tick + 60).contains(&quote.tick_after));

    if initial_tick == 60 {
        assert_eq!(quote.tick_after, 60);
    }

    let mut event = quote.to_swap_event(
        arbitrum(),
        uniswap_v3(),
        profiler.pool.pool_identifier,
        create_block_position(),
        UnixNanos::from(123),
        UnixNanos::default(),
        user_address(),
        user_address(),
    );
    event.tick = event_tick.unwrap_or(quote.tick_after);
    if liquidity_mismatch {
        event.liquidity += 1;
    }

    let before = profiler.clone();
    let result = profiler.process_swap(&event);
    if reject {
        let e = result.unwrap_err();
        assert_swap_replay_error(&e, &before, &event, &quote);
        assert_profiler_unchanged(&profiler, &before);
    } else {
        result.unwrap();
        assert_eq!(profiler.state.current_tick, event.tick);
        assert_eq!(profiler.tick_map.liquidity, event.liquidity);
        assert_eq!(
            profiler.analytics.total_swaps,
            before.analytics.total_swaps + 1
        );
    }
}

fn assert_swap_replay_error(
    e: &anyhow::Error,
    before: &PoolProfiler,
    event: &PoolSwap,
    quote: &SwapQuote,
) {
    let typed = e
        .downcast_ref::<PoolProfilerError>()
        .expect("expected PoolProfilerError");
    let location = typed.location().expect("expected event location");
    assert_eq!(location.instrument_id, before.pool.instrument_id);
    assert_eq!(location.pool_identifier, before.pool.pool_identifier);
    assert_eq!(location.block, event.block);
    assert_eq!(location.transaction_index, event.transaction_index);
    assert_eq!(location.log_index, event.log_index);
    assert_eq!(location.event_kind, PoolEventKind::Swap);
    let expected_boundary = before
        .get_active_tick_values()
        .into_iter()
        .filter(|&tick| (quote.tick_after >= tick) != (event.tick >= tick))
        .min();

    match typed {
        PoolProfilerError::SwapReplayMismatch {
            simulated_tick,
            event_tick,
            simulated_liquidity,
            event_liquidity,
            simulated_crossed_tick_count,
            anchoring_crossed_tick,
            ..
        } => {
            assert_eq!(*simulated_tick, quote.tick_after);
            assert_eq!(*event_tick, event.tick);
            assert_eq!(*simulated_liquidity, quote.liquidity_after);
            assert_eq!(*event_liquidity, event.liquidity);
            assert_eq!(*simulated_crossed_tick_count, quote.crossed_ticks.len());
            assert_eq!(*anchoring_crossed_tick, expected_boundary);
        }
        other => panic!("expected SwapReplayMismatch, was {other:?}"),
    }

    let display = typed.to_string();

    for field in [
        location.to_string(),
        format!("simulated_tick={}", quote.tick_after),
        format!("event_tick={}", event.tick),
        format!("simulated_liquidity={}", quote.liquidity_after),
        format!("event_liquidity={}", event.liquidity),
        format!("simulated_crossed_tick_count={}", quote.crossed_ticks.len()),
        format!("anchoring_crossed_tick={expected_boundary:?}"),
    ] {
        assert!(display.contains(&field), "missing {field} in {display}");
    }
}

#[rstest]
#[case::tick_only(true, false)]
#[case::liquidity_only(false, true)]
#[case::both(true, true)]
#[case::matching(false, false)]
fn test_process_swap_crossed_tick_mismatch(
    #[case] tick_mismatch: bool,
    #[case] liquidity_mismatch: bool,
) {
    let price = get_sqrt_ratio_at_tick(0);
    let mut profiler = PoolProfiler::new(Arc::new(pool_definition(None, None, Some(price))));
    profiler.initialize(price).unwrap();
    for (lower, upper) in [(-120, 120), (-60, 60)] {
        profiler
            .process_mint(&create_mint_event(lp_address(), lower, upper, 1_000_000))
            .unwrap();
    }

    profiler
        .process_fee_protocol_update(&create_fee_protocol_update(6, 0))
        .unwrap();
    let quote = profiler
        .simulate_swap_through_ticks(
            I256::from_str("10000").unwrap(),
            true,
            get_sqrt_ratio_at_tick(-90),
            true,
        )
        .unwrap();
    assert!(!quote.crossed_ticks.is_empty());
    assert!(quote.protocol_fee > U256::ZERO);
    let mut event = quote.to_swap_event(
        arbitrum(),
        uniswap_v3(),
        profiler.pool.pool_identifier,
        create_block_position(),
        UnixNanos::from(123),
        UnixNanos::default(),
        user_address(),
        user_address(),
    );

    if tick_mismatch {
        event.tick += 1;
    }

    if liquidity_mismatch {
        event.liquidity += 1;
    }

    let replay_quote = profiler
        .simulate_swap_through_ticks(event.amount0, true, event.sqrt_price_x96, true)
        .unwrap();
    assert!(!replay_quote.crossed_ticks.is_empty());
    let before = profiler.clone();
    let result = profiler.process(&DexPoolData::Swap(event.clone()));
    if tick_mismatch || liquidity_mismatch {
        let e = result.unwrap_err();
        assert_swap_replay_error(&e, &before, &event, &replay_quote);
        assert_profiler_unchanged(&profiler, &before);
    } else {
        result.unwrap();
        let mut expected = before;
        expected.apply_swap_quote(&replay_quote);
        expected.analytics.liquidity_utilization_rate = expected.liquidity_utilization_rate();
        assert_eq!(profiler.state, expected.state);
        assert_eq!(profiler.analytics, expected.analytics);
        assert_eq!(
            profiler.tick_map.get_all_ticks(),
            expected.tick_map.get_all_ticks()
        );
        assert_eq!(profiler.tick_map.liquidity, expected.tick_map.liquidity);
        assert_eq!(profiler.last_processed_ts, Some(event.ts_event));
    }
}

#[rstest]
fn test_set_fee_protocol_applies_to_state_and_snapshot(mut profiler: PoolProfiler) {
    let min_tick = PoolTick::get_min_tick(TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(TICK_SPACING);
    profiler
        .process(&DexPoolData::LiquidityUpdate(create_mint_event(
            lp_address(),
            min_tick,
            max_tick,
            10_000,
        )))
        .unwrap();

    assert_eq!(profiler.state.fee_protocol, 0);

    // SetFeeProtocol(6, 6) packs to 6 | (6 << 4) = 102.
    profiler
        .process(&DexPoolData::FeeProtocolUpdate(create_fee_protocol_update(
            6, 6,
        )))
        .unwrap();

    let snapshot = profiler.extract_snapshot().unwrap();

    assert_eq!(profiler.state.fee_protocol, 102);
    assert_eq!(snapshot.state.fee_protocol, 102);
}

#[rstest]
fn test_set_fee_protocol_changes_flash_fee_split(mut profiler: PoolProfiler) {
    // Active liquidity spanning the current tick lets flash fees accrue.
    let min_tick = PoolTick::get_min_tick(TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(TICK_SPACING);
    profiler
        .process(&DexPoolData::LiquidityUpdate(create_mint_event(
            lp_address(),
            min_tick,
            max_tick,
            10_000,
        )))
        .unwrap();

    // With fee_protocol unset (0), a flash accrues no protocol fees.
    profiler
        .process(&DexPoolData::Flash(create_flash_event(
            U256::from(100_u32),
            U256::from(100_u32),
        )))
        .unwrap();
    assert_eq!(profiler.state.protocol_fees_token0, U256::ZERO);
    assert_eq!(profiler.state.protocol_fees_token1, U256::ZERO);

    // SetFeeProtocol(4, 4): packs to 68; per-token denominator becomes 4.
    profiler
        .process(&DexPoolData::FeeProtocolUpdate(create_fee_protocol_update(
            4, 4,
        )))
        .unwrap();
    assert_eq!(profiler.state.fee_protocol, 68);

    // An identical flash now accrues paid/4 to each protocol-fee balance.
    profiler
        .process(&DexPoolData::Flash(create_flash_event(
            U256::from(100_u32),
            U256::from(100_u32),
        )))
        .unwrap();
    assert_eq!(profiler.state.protocol_fees_token0, U256::from(25_u32));
    assert_eq!(profiler.state.protocol_fees_token1, U256::from(25_u32));
}

#[rstest]
fn test_pancakeswap_set_fee_protocol_applies_basis_points_to_state_and_snapshot(
    mut profiler: PoolProfiler,
) {
    let min_tick = PoolTick::get_min_tick(TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(TICK_SPACING);
    profiler
        .process(&DexPoolData::LiquidityUpdate(create_mint_event(
            lp_address(),
            min_tick,
            max_tick,
            10_000,
        )))
        .unwrap();

    profiler
        .process(&DexPoolData::FeeProtocolUpdate(
            create_pancakeswap_fee_protocol_update(3_200, 4_000),
        ))
        .unwrap();

    let snapshot = profiler.extract_snapshot().unwrap();

    assert_eq!(profiler.state.fee_protocol, 0);
    assert_eq!(profiler.state.fee_protocol0_basis_points, Some(3_200));
    assert_eq!(profiler.state.fee_protocol1_basis_points, Some(4_000));
    assert_eq!(snapshot.state.fee_protocol, 0);
    assert_eq!(snapshot.state.fee_protocol0_basis_points, Some(3_200));
    assert_eq!(snapshot.state.fee_protocol1_basis_points, Some(4_000));
}

#[rstest]
#[case(100, 3_300)]
#[case(500, 3_400)]
#[case(2_500, 3_200)]
#[case(10_000, 3_200)]
#[case(12_345, 3_200)]
fn test_pancakeswap_profiler_seeds_default_fee_protocol_from_pool_fee(
    #[case] pool_fee: u32,
    #[case] expected_fee_protocol: u32,
) {
    let pool =
        pancakeswap_pool_definition(Some(pool_fee), Some(10), Some(encode_sqrt_ratio_x96(1, 1)));
    let profiler = PoolProfiler::new(Arc::new(pool));

    assert_eq!(profiler.state.fee_protocol, 0);
    assert_eq!(
        profiler.state.fee_protocol0_basis_points,
        Some(expected_fee_protocol)
    );
    assert_eq!(
        profiler.state.fee_protocol1_basis_points,
        Some(expected_fee_protocol)
    );
}

#[rstest]
fn test_pancakeswap_default_fee_protocol_changes_flash_fee_split() {
    let pool = pancakeswap_pool_definition(Some(500), Some(10), Some(encode_sqrt_ratio_x96(1, 1)));
    let mut profiler = PoolProfiler::new(Arc::new(pool));
    profiler.initialize(encode_sqrt_ratio_x96(1, 1)).unwrap();

    let min_tick = PoolTick::get_min_tick(10);
    let max_tick = PoolTick::get_max_tick(10);
    profiler
        .execute_mint(
            lp_address(),
            create_block_position(),
            min_tick,
            max_tick,
            10_000,
        )
        .unwrap();
    profiler
        .process(&DexPoolData::Flash(create_flash_event(
            U256::from(1_000_u32),
            U256::from(1_000_u32),
        )))
        .unwrap();

    let snapshot = profiler.extract_snapshot().unwrap();

    assert_eq!(profiler.state.fee_protocol0_basis_points, Some(3_400));
    assert_eq!(profiler.state.fee_protocol1_basis_points, Some(3_400));
    assert_eq!(profiler.state.protocol_fees_token0, U256::from(340_u32));
    assert_eq!(profiler.state.protocol_fees_token1, U256::from(340_u32));
    assert_eq!(snapshot.state.fee_protocol0_basis_points, Some(3_400));
    assert_eq!(snapshot.state.fee_protocol1_basis_points, Some(3_400));
}

#[rstest]
fn test_pancakeswap_set_fee_protocol_changes_flash_fee_split(mut profiler: PoolProfiler) {
    let min_tick = PoolTick::get_min_tick(TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(TICK_SPACING);
    profiler
        .process(&DexPoolData::LiquidityUpdate(create_mint_event(
            lp_address(),
            min_tick,
            max_tick,
            10_000,
        )))
        .unwrap();

    profiler
        .process(&DexPoolData::FeeProtocolUpdate(
            create_pancakeswap_fee_protocol_update(3_200, 4_000),
        ))
        .unwrap();

    profiler
        .process(&DexPoolData::Flash(create_flash_event(
            U256::from(1_000_u32),
            U256::from(1_000_u32),
        )))
        .unwrap();

    assert_eq!(profiler.state.protocol_fees_token0, U256::from(320_u32));
    assert_eq!(profiler.state.protocol_fees_token1, U256::from(400_u32));
}

#[rstest]
fn test_pancakeswap_snapshot_restore_preserves_fee_model_for_replay(mut profiler: PoolProfiler) {
    let min_tick = PoolTick::get_min_tick(TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(TICK_SPACING);
    profiler
        .process(&DexPoolData::LiquidityUpdate(create_mint_event(
            lp_address(),
            min_tick,
            max_tick,
            10_000,
        )))
        .unwrap();
    profiler
        .process(&DexPoolData::FeeProtocolUpdate(
            create_pancakeswap_fee_protocol_update(3_200, 4_000),
        ))
        .unwrap();

    let snapshot = profiler.extract_snapshot().unwrap();
    let mut restored = PoolProfiler::new(Arc::clone(&profiler.pool));
    restored.restore_from_snapshot(snapshot).unwrap();
    restored
        .process(&DexPoolData::Flash(create_flash_event(
            U256::from(1_000_u32),
            U256::from(1_000_u32),
        )))
        .unwrap();

    assert_eq!(restored.state.fee_protocol, 0);
    assert_eq!(restored.state.fee_protocol0_basis_points, Some(3_200));
    assert_eq!(restored.state.fee_protocol1_basis_points, Some(4_000));
    assert_eq!(restored.state.protocol_fees_token0, U256::from(320_u32));
    assert_eq!(restored.state.protocol_fees_token1, U256::from(400_u32));
}

#[rstest]
fn test_fee_protocol_collect_decrements_accrued_balances(mut profiler: PoolProfiler) {
    // Seed protocol fees: mint for active liquidity, SetFeeProtocol(4, 4), then a flash that
    // accrues paid/4 = 25 to each balance (matching test_set_fee_protocol_changes_flash_fee_split).
    let min_tick = PoolTick::get_min_tick(TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(TICK_SPACING);
    profiler
        .process(&DexPoolData::LiquidityUpdate(create_mint_event(
            lp_address(),
            min_tick,
            max_tick,
            10_000,
        )))
        .unwrap();
    profiler
        .process(&DexPoolData::FeeProtocolUpdate(create_fee_protocol_update(
            4, 4,
        )))
        .unwrap();
    profiler
        .process(&DexPoolData::Flash(create_flash_event(
            U256::from(100_u32),
            U256::from(100_u32),
        )))
        .unwrap();
    assert_eq!(profiler.state.protocol_fees_token0, U256::from(25_u32));
    assert_eq!(profiler.state.protocol_fees_token1, U256::from(25_u32));

    // A CollectProtocol withdrawal decrements each balance by the withdrawn amount, leaving the
    // on-chain remainder. Asymmetric amounts catch a token0/token1 swap.
    profiler
        .process(&DexPoolData::FeeProtocolCollect(
            create_fee_protocol_collect(20, 24),
        ))
        .unwrap();
    assert_eq!(profiler.state.protocol_fees_token0, U256::from(5_u32));
    assert_eq!(profiler.state.protocol_fees_token1, U256::from(1_u32));

    // A withdrawal larger than the tracked balance saturates to zero rather than underflowing.
    profiler
        .process(&DexPoolData::FeeProtocolCollect(
            create_fee_protocol_collect(1_000, 1_000),
        ))
        .unwrap();
    assert_eq!(profiler.state.protocol_fees_token0, U256::ZERO);
    assert_eq!(profiler.state.protocol_fees_token1, U256::ZERO);
}

#[rstest]
fn test_compare_pool_profiler_reports_exact_match(mut profiler: PoolProfiler) {
    let min_tick = PoolTick::get_min_tick(TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(TICK_SPACING);
    let mint_event = create_mint_event(lp_address(), min_tick, max_tick, 10000);
    profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    let mut snapshot = profiler.extract_snapshot().unwrap();
    snapshot.state.fee_growth_global_0 = U256::from(11_u8);
    snapshot.state.fee_growth_global_1 = U256::from(19_u8);
    snapshot.ticks[0].fee_growth_outside_0 = U256::from(3_u8);
    snapshot.ticks[0].fee_growth_outside_1 = U256::from(5_u8);
    snapshot.positions[0].fee_growth_inside_0_last = U256::from(7_u8);
    snapshot.positions[0].fee_growth_inside_1_last = U256::from(13_u8);
    snapshot.positions[0].tokens_owed_0 = 2;
    snapshot.positions[0].tokens_owed_1 = 4;
    profiler.restore_from_snapshot(snapshot.clone()).unwrap();

    assert_eq!(
        compare_pool_profiler_detailed(&profiler, &snapshot),
        PoolProfilerComparison::Match
    );
    assert!(PoolProfilerComparison::Match.is_exact_match());
    assert!(compare_pool_profiler(&profiler, &snapshot));
}

#[rstest]
fn test_compare_pool_profiler_reports_sqrt_only_mismatch(mut profiler: PoolProfiler) {
    let min_tick = PoolTick::get_min_tick(TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(TICK_SPACING);
    let mint_event = create_mint_event(lp_address(), min_tick, max_tick, 10000);
    profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    let mut snapshot = profiler.extract_snapshot().unwrap();
    snapshot.state.price_sqrt_ratio_x96 += U160::from(1_u8);
    assert_eq!(
        get_tick_at_sqrt_ratio(snapshot.state.price_sqrt_ratio_x96),
        profiler.state.current_tick
    );

    assert_eq!(
        compare_pool_profiler_detailed(&profiler, &snapshot),
        PoolProfilerComparison::SqrtPriceMismatch
    );
    assert!(PoolProfilerComparison::SqrtPriceMismatch.is_valid_for_snapshot());
    assert!(!compare_pool_profiler(&profiler, &snapshot));
}

#[rstest]
fn test_compare_pool_profiler_reports_fee_protocol_only_mismatch(mut profiler: PoolProfiler) {
    let min_tick = PoolTick::get_min_tick(TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(TICK_SPACING);
    let mint_event = create_mint_event(lp_address(), min_tick, max_tick, 10000);
    profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    // Profiler fee protocol lags on-chain until SetFeeProtocol events are indexed and replayed
    let mut snapshot = profiler.extract_snapshot().unwrap();
    snapshot.state.fee_protocol = 68;

    assert_eq!(
        compare_pool_profiler_detailed(&profiler, &snapshot),
        PoolProfilerComparison::FeeProtocolMismatch
    );
    assert!(PoolProfilerComparison::FeeProtocolMismatch.is_valid_for_snapshot());
    assert!(!PoolProfilerComparison::FeeProtocolMismatch.is_exact_match());
    assert!(!compare_pool_profiler(&profiler, &snapshot));
}

#[rstest]
#[case(true, false)]
#[case(false, true)]
#[case(true, true)]
fn test_compare_pool_profiler_reports_protocol_fees_only_mismatch(
    mut profiler: PoolProfiler,
    #[case] bump_token0: bool,
    #[case] bump_token1: bool,
) {
    let min_tick = PoolTick::get_min_tick(TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(TICK_SPACING);
    let mint_event = create_mint_event(lp_address(), min_tick, max_tick, 10000);
    profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    // Accrued protocol-fee balances can diverge from the on-chain snapshot through per-step
    // rounding during replay accrual, while all structural state still matches.
    let mut snapshot = profiler.extract_snapshot().unwrap();
    if bump_token0 {
        snapshot.state.protocol_fees_token0 += U256::from(1_u8);
    }

    if bump_token1 {
        snapshot.state.protocol_fees_token1 += U256::from(1_u8);
    }

    assert_eq!(
        compare_pool_profiler_detailed(&profiler, &snapshot),
        PoolProfilerComparison::ProtocolFeesMismatch
    );
    assert!(PoolProfilerComparison::ProtocolFeesMismatch.is_valid_for_snapshot());
    assert!(!PoolProfilerComparison::ProtocolFeesMismatch.is_exact_match());
    assert!(!compare_pool_profiler(&profiler, &snapshot));
}

#[rstest]
fn test_compare_pool_profiler_reports_structural_mismatch(mut profiler: PoolProfiler) {
    let min_tick = PoolTick::get_min_tick(TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(TICK_SPACING);
    let mint_event = create_mint_event(lp_address(), min_tick, max_tick, 10000);
    profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    let mut snapshot = profiler.extract_snapshot().unwrap();
    snapshot.state.liquidity += 1;

    assert_eq!(
        compare_pool_profiler_detailed(&profiler, &snapshot),
        PoolProfilerComparison::Mismatch
    );
    assert!(!PoolProfilerComparison::Mismatch.is_valid_for_snapshot());
}

#[rstest]
#[case::current_tick(|snapshot: &mut PoolSnapshot| snapshot.state.current_tick += 1, PoolProfilerComparison::Mismatch)]
#[case::tick_net(|snapshot: &mut PoolSnapshot| snapshot.ticks[0].liquidity_net += 1, PoolProfilerComparison::Mismatch)]
#[case::tick_gross(|snapshot: &mut PoolSnapshot| snapshot.ticks[0].liquidity_gross += 1, PoolProfilerComparison::Mismatch)]
#[case::tick_missing(|snapshot: &mut PoolSnapshot| snapshot.ticks[0].value += 1, PoolProfilerComparison::Mismatch)]
#[case::position_liquidity(|snapshot: &mut PoolSnapshot| snapshot.positions[0].liquidity += 1, PoolProfilerComparison::Mismatch)]
#[case::position_missing(|snapshot: &mut PoolSnapshot| snapshot.positions[0].tick_upper -= 1, PoolProfilerComparison::Mismatch)]
#[case::fee_share_token0(
    |snapshot: &mut PoolSnapshot| snapshot.state.fee_protocol0_basis_points = Some(3_200),
    PoolProfilerComparison::FeeProtocolMismatch
)]
#[case::fee_share_token1(
    |snapshot: &mut PoolSnapshot| snapshot.state.fee_protocol1_basis_points = Some(4_000),
    PoolProfilerComparison::FeeProtocolMismatch
)]
#[case::global_fee_growth_token0(
    |snapshot: &mut PoolSnapshot| snapshot.state.fee_growth_global_0 += Q128,
    PoolProfilerComparison::FeeAccountingMismatch
)]
#[case::global_fee_growth_token1(
    |snapshot: &mut PoolSnapshot| snapshot.state.fee_growth_global_1 += Q128,
    PoolProfilerComparison::FeeAccountingMismatch
)]
#[case::tick_fee_growth_token0(
    |snapshot: &mut PoolSnapshot| snapshot.ticks[0].fee_growth_outside_0 += Q128,
    PoolProfilerComparison::FeeAccountingMismatch
)]
#[case::tick_fee_growth_token1(
    |snapshot: &mut PoolSnapshot| snapshot.ticks[0].fee_growth_outside_1 += Q128,
    PoolProfilerComparison::FeeAccountingMismatch
)]
#[case::position_fee_growth_token0(
    |snapshot: &mut PoolSnapshot| snapshot.positions[0].fee_growth_inside_0_last += Q128,
    PoolProfilerComparison::FeeAccountingMismatch
)]
#[case::position_fee_growth_token1(
    |snapshot: &mut PoolSnapshot| snapshot.positions[0].fee_growth_inside_1_last += Q128,
    PoolProfilerComparison::FeeAccountingMismatch
)]
#[case::position_tokens_owed_token0(
    |snapshot: &mut PoolSnapshot| snapshot.positions[0].tokens_owed_0 += 1_u128 << 64,
    PoolProfilerComparison::FeeAccountingMismatch
)]
#[case::position_tokens_owed_token1(
    |snapshot: &mut PoolSnapshot| snapshot.positions[0].tokens_owed_1 += 1_u128 << 64,
    PoolProfilerComparison::FeeAccountingMismatch
)]
#[case::sqrt_precedes_fees(
    |snapshot: &mut PoolSnapshot| {
        snapshot.state.price_sqrt_ratio_x96 += U160::from(1_u8);
        snapshot.state.fee_protocol = 68;
        snapshot.state.protocol_fees_token0 += U256::from(1_u8);
        snapshot.ticks[0].fee_growth_outside_0 += U256::from(1_u8);
    },
    PoolProfilerComparison::SqrtPriceMismatch
)]
#[case::fee_protocol_precedes_balances(
    |snapshot: &mut PoolSnapshot| {
        snapshot.state.fee_protocol = 68;
        snapshot.state.protocol_fees_token0 += U256::from(1_u8);
        snapshot.positions[0].fee_growth_inside_1_last += U256::from(1_u8);
    },
    PoolProfilerComparison::FeeProtocolMismatch
)]
#[case::protocol_balances_precede_fee_accounting(
    |snapshot: &mut PoolSnapshot| {
        snapshot.state.protocol_fees_token1 += U256::from(1_u8);
        snapshot.state.fee_growth_global_0 += U256::from(1_u8);
    },
    PoolProfilerComparison::ProtocolFeesMismatch
)]
#[case::state_precedes_sqrt(
    |snapshot: &mut PoolSnapshot| {
        snapshot.state.current_tick += 1;
        snapshot.state.price_sqrt_ratio_x96 += U160::from(1_u8);
        snapshot.state.fee_growth_global_1 += U256::from(1_u8);
    },
    PoolProfilerComparison::Mismatch
)]
#[case::ticks_precede_nonstructural_mismatches(
    |snapshot: &mut PoolSnapshot| {
        snapshot.ticks[0].liquidity_net += 1;
        snapshot.state.price_sqrt_ratio_x96 += U160::from(1_u8);
        snapshot.state.fee_protocol = 68;
        snapshot.state.protocol_fees_token0 += U256::from(1_u8);
        snapshot.positions[0].tokens_owed_0 += 1;
    },
    PoolProfilerComparison::Mismatch
)]
fn test_compare_pool_profiler_classifies_snapshot_mismatches(
    mut profiler: PoolProfiler,
    #[case] change: fn(&mut PoolSnapshot),
    #[case] expected: PoolProfilerComparison,
) {
    let min_tick = PoolTick::get_min_tick(TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(TICK_SPACING);
    let mint_event = create_mint_event(lp_address(), min_tick, max_tick, 10_000);
    profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();
    let mut snapshot = profiler.extract_snapshot().unwrap();
    change(&mut snapshot);

    let comparison = compare_pool_profiler_detailed(&profiler, &snapshot);
    assert_eq!(comparison, expected);
    assert_eq!(
        comparison.is_valid_for_snapshot(),
        expected != PoolProfilerComparison::Mismatch
    );
}

#[rstest]
fn test_extract_snapshot_uses_last_processed_event_provenance(mut profiler: PoolProfiler) {
    let min_tick = PoolTick::get_min_tick(TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(TICK_SPACING);
    let mut mint_event = create_mint_event(lp_address(), min_tick, max_tick, 10000);
    let event_ts = UnixNanos::from(profiler.pool.ts_init.as_u64() + 1_000_000_000);
    let block_hash =
        "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
    mint_event.ts_event = event_ts;
    mint_event.block_hash = Some(block_hash.clone());
    profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    let snapshot = profiler.extract_snapshot().unwrap();

    assert_eq!(snapshot.ts_event, event_ts);
    assert_eq!(snapshot.ts_init, event_ts);
    assert_eq!(snapshot.block_position.block_hash, Some(block_hash));
    assert_ne!(snapshot.ts_event, profiler.pool.ts_init);
}

#[rstest]
fn test_extract_snapshot_without_events_returns_error(profiler: PoolProfiler) {
    // A pool that was initialized but processed no Mint/Burn/Swap events has no watermark, so the
    // snapshot cannot be anchored. This must surface as a recoverable error, not a panic.
    let result = profiler.extract_snapshot();

    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("no events processed yet")
    );
}

// Follow Uniswapv3 official tests
// Initialize pool profiler here https://github.com/Uniswap/v3-core/blob/main/test/UniswapV3Pool.spec.ts#L194
#[fixture]
fn uni_pool_profiler() -> PoolProfiler {
    let pool_definition = pool_definition(None, None, None);
    let mut profiler = PoolProfiler::new(Arc::new(pool_definition));
    profiler.initialize(sqrt_price_x98()).unwrap();
    let min_tick = PoolTick::get_min_tick(TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(TICK_SPACING);
    let mint_event = create_mint_event(lp_address(), min_tick, max_tick, 3161);
    profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();
    profiler
}

// LOW fee tier pool (500 = 0.05%, tick spacing = 10) for matching Solidity tests
// Matches: https://github.com/Uniswap/v3-core/blob/main/test/UniswapV3Pool.spec.ts#L531
#[fixture]
fn low_fee_pool_profiler() -> PoolProfiler {
    const LOW_FEE_TICK_SPACING: i32 = 10;

    let pool_definition = pool_definition(Some(500), Some(10), Some(encode_sqrt_ratio_x96(1, 1)));
    let mut profiler = PoolProfiler::new(Arc::new(pool_definition));
    profiler.initialize(encode_sqrt_ratio_x96(1, 1)).unwrap(); // Initialize at 1:1 price (tick 0)

    // Mint initial liquidity to match Solidity test setup (initializeLiquidityAmount = 2e18)
    let min_tick = PoolTick::get_min_tick(LOW_FEE_TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(LOW_FEE_TICK_SPACING);
    let initial_liquidity = expand_to_18_decimals(2);

    profiler
        .execute_mint(
            lp_address(),
            create_block_position(),
            min_tick,
            max_tick,
            initial_liquidity,
        )
        .unwrap();

    profiler
}

// MEDIUM fee tier pool (3000 = 0.3%, tick spacing = 60) for matching Solidity tests
// Matches: https://github.com/Uniswap/v3-core/blob/main/test/UniswapV3Pool.spec.ts#L564
#[fixture]
fn medium_fee_pool_profiler() -> PoolProfiler {
    const MEDIUM_FEE_TICK_SPACING: i32 = 60;

    let pool_definition = pool_definition(Some(3000), Some(60), Some(encode_sqrt_ratio_x96(1, 1)));
    let mut profiler = PoolProfiler::new(Arc::new(pool_definition));
    profiler.initialize(encode_sqrt_ratio_x96(1, 1)).unwrap(); // Initialize at 1:1 price (tick 0)

    // Mint initial liquidity to match Solidity test setup (initializeLiquidityAmount = 2e18)
    let min_tick = PoolTick::get_min_tick(MEDIUM_FEE_TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(MEDIUM_FEE_TICK_SPACING);
    let initial_liquidity = expand_to_18_decimals(2);

    profiler
        .execute_mint(
            lp_address(),
            create_block_position(),
            min_tick,
            max_tick,
            initial_liquidity,
        )
        .unwrap();

    profiler
}

// Empty LOW fee tier pool (500 = 0.05%, tick spacing = 10) with no initial liquidity
// For tests that need to control liquidity from scratch
#[fixture]
fn empty_low_fee_pool_profiler() -> PoolProfiler {
    let pool_definition = pool_definition(Some(500), Some(10), Some(encode_sqrt_ratio_x96(1, 1)));
    let mut profiler = PoolProfiler::new(Arc::new(pool_definition));
    profiler.initialize(encode_sqrt_ratio_x96(1, 1)).unwrap(); // Initialize at 1:1 price (tick 0)
    profiler
}

#[rstest]
fn test_liquidity_utilization_rate_partial_history_replay() {
    let price = encode_sqrt_ratio_x96(1, 1);
    let pool = Arc::new(pool_definition(Some(3000), Some(60), Some(price)));
    let mut canonical = PoolProfiler::new(pool.clone());
    canonical.initialize(price).unwrap();
    canonical
        .execute_mint(
            lp_address(),
            create_block_position(),
            -60,
            60,
            1_000_000_000_000_000_000,
        )
        .unwrap();
    let recent_mint = canonical
        .execute_mint(user_address(), create_block_position(), -60, 60, 1)
        .unwrap();
    let swap = canonical
        .execute_swap(
            user_address(),
            user_address(),
            create_block_position(),
            true,
            I256::ONE,
            MIN_SQRT_RATIO + U160::from(1),
        )
        .unwrap();
    let mut partial = PoolProfiler::new(pool);
    partial.initialize(price).unwrap();
    partial.process_mint(&recent_mint).unwrap();
    partial.process_swap(&swap).unwrap();

    assert_eq!(canonical.liquidity_utilization_rate(), 1.0);
    assert_eq!(swap.amount0, I256::ONE);
    assert_eq!(swap.amount1, I256::ZERO);
    assert_eq!(partial.get_active_liquidity(), 1_000_000_000_000_000_001);
    assert_eq!(partial.get_total_liquidity(), U256::ONE);
    assert_eq!(
        partial.liquidity_utilization_rate(),
        1_000_000_000_000_000_000.0
    );
    assert_eq!(
        partial.analytics.liquidity_utilization_rate,
        1_000_000_000_000_000_000.0
    );
    assert_eq!(partial.analytics.total_swaps, 1);
    assert_eq!(partial.state.current_tick, swap.tick);
    assert_eq!(partial.state.price_sqrt_ratio_x96, swap.sqrt_price_x96);

    canonical
        .execute_mint(
            lp_address(),
            create_block_position(),
            60,
            120,
            2_000_000_000_000_000_000,
        )
        .unwrap();

    assert_eq!(canonical.liquidity_utilization_rate(), 0.333_333);
}

#[rstest]
fn test_uni_pool_profiler_initial_state(uni_pool_profiler: PoolProfiler) {
    assert_eq!(uni_pool_profiler.state.current_tick, -23028);
    assert_eq!(uni_pool_profiler.get_active_tick_count(), 2);
    assert_eq!(uni_pool_profiler.get_total_active_positions(), 1);
    let max_tick = PoolTick::get_max_tick(TICK_SPACING);
    let min_tick = PoolTick::get_min_tick(TICK_SPACING);
    let position = uni_pool_profiler
        .get_position(&lp_address(), min_tick, max_tick)
        .expect("Position should exist");
    assert_eq!(position.liquidity, 3161);
    assert_eq!(position.total_amount0_deposited, U256::from(9996_u32));
    assert_eq!(position.total_amount1_deposited, U256::from(1000_u32));
    assert_eq!(uni_pool_profiler.get_active_liquidity(), 3161);
    assert_eq!(
        uni_pool_profiler.get_active_liquidity(),
        uni_pool_profiler.get_total_liquidity_from_active_positions(),
        "Tick map liquidity should match sum of active positions"
    );
    assert_eq!(uni_pool_profiler.get_total_active_positions(), 1);
    assert_eq!(uni_pool_profiler.get_total_inactive_positions(), 0);

    // Liquidity utilization should be 100% since all liquidity is in-range
    assert_eq!(uni_pool_profiler.get_total_liquidity(), 3161);
    assert_eq!(uni_pool_profiler.liquidity_utilization_rate(), 1.0);
}

#[rstest]
fn test_mint_above_current_price(mut uni_pool_profiler: PoolProfiler) {
    let lower_tick = -22980;
    let upper_tick = 0;
    let liquidity = 10000;
    let mint_event = create_mint_event(lp_address(), lower_tick, upper_tick, liquidity);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();
    // We minted a position which doesn't contain active tick -23028 from initial univ3 setup
    // So active position count will stay 1, but inactive position count will be 1
    assert_eq!(uni_pool_profiler.get_total_active_positions(), 1);
    assert_eq!(uni_pool_profiler.get_total_inactive_positions(), 1);
    let position = uni_pool_profiler
        .get_position(&lp_address(), lower_tick, upper_tick)
        .expect("Position should exist");
    assert_eq!(position.liquidity, liquidity);
    assert_eq!(position.tick_lower, lower_tick);
    assert_eq!(position.tick_upper, upper_tick);
    assert_eq!(position.total_amount0_deposited, 21549);
    assert_eq!(position.total_amount1_deposited, 0);
    // We have 4 active ticks (min and max from initial setup and new -22980 and 0)
    assert_eq!(uni_pool_profiler.get_active_tick_count(), 4);
    let mut active_tick_values = uni_pool_profiler.get_active_tick_values();
    active_tick_values.sort_unstable();
    assert_eq!(
        active_tick_values,
        vec![-887_220, lower_tick, upper_tick, 887_220]
    );
    assert!(
        uni_pool_profiler
            .get_tick(lower_tick)
            .is_some_and(PoolTick::is_active)
    );
    assert!(
        uni_pool_profiler
            .get_tick(upper_tick)
            .is_some_and(PoolTick::is_active)
    );
}

#[rstest]
fn test_max_tick_with_high_leverage(mut uni_pool_profiler: PoolProfiler) {
    let max_tick = PoolTick::get_max_tick(TICK_SPACING);
    let lower_tick = max_tick - (TICK_SPACING);
    let upper_tick = max_tick;
    let liquidity = U256::from(2_u128).pow(U256::from(102_u128)).to::<u128>();

    let mint_event = create_mint_event(lp_address(), lower_tick, upper_tick, liquidity);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    let position = uni_pool_profiler
        .get_position(&lp_address(), lower_tick, upper_tick)
        .expect("Position should exist");
    assert_eq!(position.liquidity, liquidity);
    assert_eq!(position.tick_lower, lower_tick);
    assert_eq!(position.tick_upper, upper_tick);
    assert_eq!(
        position.total_amount0_deposited,
        U256::from(828_011_525_u32)
    );
    assert_eq!(position.total_amount1_deposited, U256::ZERO);
    // We have only three active ticks, and max_tick is updated two times (from init mint and this mint)
    assert_eq!(uni_pool_profiler.get_active_tick_count(), 3);
    assert!(
        uni_pool_profiler
            .tick_map
            .get_tick(max_tick)
            .is_some_and(|tick| tick.updates_count == 2)
    );
    let mut active_tick_values = uni_pool_profiler.get_active_tick_values();
    active_tick_values.sort_unstable();
    assert_eq!(active_tick_values, vec![-887_220, lower_tick, max_tick]);
}

#[rstest]
fn test_minting_works_for_max_tick(mut uni_pool_profiler: PoolProfiler) {
    let max_tick = PoolTick::get_max_tick(TICK_SPACING);
    let lower_tick = -22980;
    let upper_tick = max_tick;
    let liquidity = 10000;

    let mint_event = create_mint_event(lp_address(), lower_tick, upper_tick, liquidity);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    let position = uni_pool_profiler
        .get_position(&lp_address(), lower_tick, upper_tick)
        .expect("Position should exist");
    assert_eq!(position.liquidity, liquidity);
    assert_eq!(position.tick_lower, lower_tick);
    assert_eq!(position.tick_upper, upper_tick);
    assert_eq!(position.total_amount0_deposited, U256::from(31549_u32));
    assert_eq!(position.total_amount1_deposited, U256::ZERO);
    // We touched max_tick once more, so it updated two times, but -22980 tick only once
    assert!(
        uni_pool_profiler
            .tick_map
            .get_tick(lower_tick)
            .is_some_and(|tick| tick.updates_count == 1)
    );
    assert!(
        uni_pool_profiler
            .tick_map
            .get_tick(upper_tick)
            .is_some_and(|tick| tick.updates_count == 2)
    );
    let mut active_tick_values = uni_pool_profiler.get_active_tick_values();
    active_tick_values.sort_unstable();
    assert_eq!(active_tick_values, vec![-887_220, lower_tick, max_tick]);
}

#[rstest]
fn test_if_removing_of_liquidity_works_after_mint(mut uni_pool_profiler: PoolProfiler) {
    let lower_tick = -240;
    let upper_tick = 0;
    let liquidity = 10000;

    let mint_event = create_mint_event(lp_address(), lower_tick, upper_tick, liquidity);
    let burn_event = create_burn_event(lp_address(), lower_tick, upper_tick, liquidity);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(burn_event))
        .unwrap();

    // We will have one active position from init and this one which we
    // first minted then burned so its inactive and
    assert_eq!(uni_pool_profiler.get_total_active_positions(), 1);
    // Active tick count stay the same from min and max_tick in init fixture
    assert_eq!(uni_pool_profiler.get_active_tick_count(), 2);
    assert_eq!(uni_pool_profiler.get_total_inactive_positions(), 1);
    assert_eq!(uni_pool_profiler.analytics.total_mints, 2);
    assert_eq!(uni_pool_profiler.analytics.total_burns, 1);
    assert_eq!(uni_pool_profiler.analytics.total_fee_collects, 0);
    assert_eq!(uni_pool_profiler.analytics.total_swaps, 0);

    // Lets inspect the state before fee collect
    if let Some(position) = uni_pool_profiler.get_position(&lp_address(), lower_tick, upper_tick) {
        let (amount0, amount1) =
            get_amounts_for_liquidity(sqrt_price_x98(), upper_tick, lower_tick, liquidity, true);
        assert_eq!(position.liquidity, 0);
        assert_eq!(position.total_amount0_deposited, amount0);
        assert_eq!(position.total_amount1_deposited, amount1);
        // With burn we didn't collect anything so and tokens stays in tokens_owned_* variables
        assert_eq!(position.total_amount0_collected, 0);
        assert_eq!(position.total_amount1_collected, 0);
        assert_eq!(position.tokens_owed_0, 120);
        assert_eq!(position.tokens_owed_1, 0);
    }

    // Run the collect and inspect the state
    let collect_event = create_collect_event(lower_tick, upper_tick, u128::MAX, u128::MAX);
    uni_pool_profiler
        .process(&DexPoolData::FeeCollect(collect_event))
        .unwrap();

    // After collect, position should be cleaned up since it's completely empty
    assert!(
        uni_pool_profiler
            .get_position(&lp_address(), lower_tick, upper_tick)
            .is_none(),
        "Position should be cleaned up after collecting all fees"
    );

    // Verify position is no longer counted
    assert_eq!(uni_pool_profiler.get_total_active_positions(), 1); // Only init position
    assert_eq!(uni_pool_profiler.get_total_inactive_positions(), 0); // Cleaned up
}

#[rstest]
fn test_if_we_correctly_add_and_remove_liquidity_gross_after_every_updates(
    mut uni_pool_profiler: PoolProfiler,
) {
    let mint_event = create_mint_event(lp_address(), -240, 0, 100);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();
    // Target ticks have liquidity_gross correctly set
    assert_eq!(
        uni_pool_profiler
            .tick_map
            .get_tick(-240)
            .unwrap()
            .liquidity_gross,
        100
    );
    assert_eq!(
        uni_pool_profiler
            .tick_map
            .get_tick(0)
            .unwrap()
            .liquidity_gross,
        100
    );
    // Some other ticks have liquidity_gross zero
    assert!(uni_pool_profiler.tick_map.get_tick(TICK_SPACING).is_none());
    assert!(
        uni_pool_profiler
            .tick_map
            .get_tick(TICK_SPACING * 2)
            .is_none()
    );

    // Mint again at -240 and at TICK_SPACING
    let mint_event = create_mint_event(lp_address(), -240, TICK_SPACING, 150);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();
    assert_eq!(
        uni_pool_profiler
            .tick_map
            .get_tick(-240)
            .unwrap()
            .liquidity_gross,
        250
    );
    assert_eq!(
        uni_pool_profiler
            .tick_map
            .get_tick(0)
            .unwrap()
            .liquidity_gross,
        100
    );
    assert_eq!(
        uni_pool_profiler
            .tick_map
            .get_tick(TICK_SPACING)
            .unwrap()
            .liquidity_gross,
        150
    );
    assert!(
        uni_pool_profiler
            .tick_map
            .get_tick(TICK_SPACING * 2)
            .is_none()
    );

    // Mint again at 0 and at TICK_SPACING * 2
    let mint_event = create_mint_event(lp_address(), 0, TICK_SPACING * 2, 60);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();
    assert_eq!(
        uni_pool_profiler
            .tick_map
            .get_tick(-240)
            .unwrap()
            .liquidity_gross,
        250
    );
    assert_eq!(
        uni_pool_profiler
            .tick_map
            .get_tick(0)
            .unwrap()
            .liquidity_gross,
        160
    );
    assert_eq!(
        uni_pool_profiler
            .tick_map
            .get_tick(TICK_SPACING)
            .unwrap()
            .liquidity_gross,
        150
    );
    assert_eq!(
        uni_pool_profiler
            .tick_map
            .get_tick(TICK_SPACING * 2)
            .unwrap()
            .liquidity_gross,
        60
    );

    // Burn at tick -240 and 0
    let burn_event = create_burn_event(lp_address(), -240, 0, 90);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(burn_event))
        .unwrap();
    assert_eq!(
        uni_pool_profiler
            .tick_map
            .get_tick(-240)
            .unwrap()
            .liquidity_gross,
        160
    ); // 250 -90
    assert_eq!(
        uni_pool_profiler
            .tick_map
            .get_tick(0)
            .unwrap()
            .liquidity_gross,
        70
    ); // 160 -90
    assert_eq!(
        uni_pool_profiler
            .tick_map
            .get_tick(TICK_SPACING)
            .unwrap()
            .liquidity_gross,
        150
    ); // untouched

    // Burn again to clear the remaining 10 from position (-240, 0)
    let burn_event = create_burn_event(lp_address(), -240, 0, 10);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(burn_event))
        .unwrap();
    assert_eq!(
        uni_pool_profiler
            .tick_map
            .get_tick(-240)
            .unwrap()
            .liquidity_gross,
        150
    ); // 160 - 10
    assert_eq!(
        uni_pool_profiler
            .tick_map
            .get_tick(0)
            .unwrap()
            .liquidity_gross,
        60
    ); // 70 - 10
}

#[rstest]
fn test_burn_uninitialized_position(mut uni_pool_profiler: PoolProfiler) {
    let burn_event = create_burn_event(lp_address(), -240, 0, 100);
    let before = uni_pool_profiler.clone();

    let result = uni_pool_profiler.process(&DexPoolData::LiquidityUpdate(burn_event));

    assert_eq!(
        result.unwrap_err().to_string(),
        "Position liquidity 0 is less than the requested burn amount of 100",
    );
    assert_profiler_unchanged(&uni_pool_profiler, &before);
}

#[rstest]
fn test_position_fee_growth_and_tokens_owed_after_swaps(mut uni_pool_profiler: PoolProfiler) {
    // https://github.com/Uniswap/v3-core/blob/main/test/UniswapV3Pool.spec.ts#L510
    let lower_tick = PoolTick::get_min_tick(TICK_SPACING) + TICK_SPACING;
    let upper_tick = PoolTick::get_max_tick(TICK_SPACING) - TICK_SPACING;

    // Mint position with 1e18 liquidity for "other" address
    let mint_event = create_mint_event(
        other_address(),
        lower_tick,
        upper_tick,
        expand_to_18_decimals(1),
    );
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    // Execute swaps to generate fees
    // Swap 0.1e18 token0 for token1
    uni_pool_profiler.apply_swap_quote(
        &uni_pool_profiler
            .swap_exact_in(
                U256::from(expand_to_18_decimals(1)) / U256::from(10),
                true,
                None,
            )
            .unwrap(),
    );

    // Swap 0.01e18 token1 for token0
    uni_pool_profiler.apply_swap_quote(
        &uni_pool_profiler
            .swap_exact_in(
                U256::from(expand_to_18_decimals(1)) / U256::from(100),
                false,
                None,
            )
            .unwrap(),
    );

    // Now mint 1 wei of liquidity for "lp_address" (wallet) - this creates a NEW position
    let mint_1_wei = create_mint_event(lp_address(), lower_tick, upper_tick, 1);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_1_wei))
        .unwrap();

    // Verify position state after minting 1 wei (this is a fresh position for lp_address)
    let position = uni_pool_profiler
        .get_position(&lp_address(), lower_tick, upper_tick)
        .expect("Position should exist");

    assert_eq!(position.liquidity, 1);
    assert_eq!(
        position.fee_growth_inside_0_last,
        U256::from_str("102084710076281216349243831104605583").unwrap()
    );
    assert_eq!(
        position.fee_growth_inside_1_last,
        U256::from_str("10208471007628121634924383110460558").unwrap()
    );
    assert_eq!(position.tokens_owed_0, 0, "tokens owed 0 before burn");
    assert_eq!(position.tokens_owed_1, 0, "tokens owed 1 before burn");

    // Burn the 1 wei of liquidity
    let burn_1_wei = create_burn_event(lp_address(), lower_tick, upper_tick, 1);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(burn_1_wei))
        .unwrap();

    // Verify position state after burning
    let position_after = uni_pool_profiler
        .get_position(&lp_address(), lower_tick, upper_tick)
        .expect("Position should exist");

    assert_eq!(position_after.liquidity, 0);
    assert_eq!(
        position_after.fee_growth_inside_0_last,
        U256::from_str("102084710076281216349243831104605583").unwrap()
    );
    assert_eq!(
        position_after.fee_growth_inside_1_last,
        U256::from_str("10208471007628121634924383110460558").unwrap()
    );
    assert_eq!(position_after.tokens_owed_0, 3, "tokens owed 0 after burn");
    assert_eq!(position_after.tokens_owed_1, 0, "tokens owed 1 after burn");
}

#[rstest]
fn test_position_fees_accrue_on_liquidity_before_update(mut uni_pool_profiler: PoolProfiler) {
    let lower_tick = PoolTick::get_min_tick(TICK_SPACING) + TICK_SPACING;
    let upper_tick = PoolTick::get_max_tick(TICK_SPACING) - TICK_SPACING;
    let liquidity = expand_to_18_decimals(1);
    let mint_event = create_mint_event(other_address(), lower_tick, upper_tick, liquidity);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();
    uni_pool_profiler.apply_swap_quote(
        &uni_pool_profiler
            .swap_exact_in(U256::from(liquidity) / U256::from(10), true, None)
            .unwrap(),
    );
    uni_pool_profiler.apply_swap_quote(
        &uni_pool_profiler
            .swap_exact_in(U256::from(liquidity) / U256::from(100), false, None)
            .unwrap(),
    );

    // A new position must not earn fees accrued before it existed
    let late_mint = create_mint_event(lp_address(), lower_tick, upper_tick, liquidity);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(late_mint))
        .unwrap();

    // A full burn must keep the fees earned on the liquidity it removes
    let full_burn = create_burn_event(other_address(), lower_tick, upper_tick, liquidity);
    let burn_amount0 = FullMath::truncate_to_u128(full_burn.amount0);
    let burn_amount1 = FullMath::truncate_to_u128(full_burn.amount1);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(full_burn))
        .unwrap();

    let late_position = uni_pool_profiler
        .get_position(&lp_address(), lower_tick, upper_tick)
        .expect("late position should exist");
    let burned_position = uni_pool_profiler
        .get_position(&other_address(), lower_tick, upper_tick)
        .expect("burned position should keep tokens owed");
    assert_eq!(late_position.liquidity, liquidity);
    assert_eq!(late_position.tokens_owed_0, 0);
    assert_eq!(late_position.tokens_owed_1, 0);
    assert_eq!(burned_position.liquidity, 0);
    assert_eq!(
        burned_position.tokens_owed_0,
        burn_amount0 + 299_999_999_999_999
    );
    assert_eq!(
        burned_position.tokens_owed_1,
        burn_amount1 + 29_999_999_999_999
    );
}

#[rstest]
fn test_does_not_clear_position_fee_growth_snapshot_if_no_more_liquidity(
    mut medium_fee_pool_profiler: PoolProfiler,
) {
    // https://github.com/Uniswap/v3-core/blob/main/test/UniswapV3Pool.spec.ts#L564
    const MEDIUM_FEE_TICK_SPACING: i32 = 60;
    let min_tick = PoolTick::get_min_tick(MEDIUM_FEE_TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(MEDIUM_FEE_TICK_SPACING);

    // Mint 1e18 liquidity for "other" address
    let mint_event = create_mint_event(
        other_address(),
        min_tick,
        max_tick,
        expand_to_18_decimals(1),
    );
    medium_fee_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    // Execute swaps to generate fees
    // Swap 1e18 token0 for token1
    medium_fee_pool_profiler.apply_swap_quote(
        &medium_fee_pool_profiler
            .swap_exact_in(U256::from(expand_to_18_decimals(1)), true, None)
            .unwrap(),
    );

    // Swap 1e18 token1 for token0
    medium_fee_pool_profiler.apply_swap_quote(
        &medium_fee_pool_profiler
            .swap_exact_in(U256::from(expand_to_18_decimals(1)), false, None)
            .unwrap(),
    );

    // Burn all liquidity
    let burn_event = create_burn_event(
        other_address(),
        min_tick,
        max_tick,
        expand_to_18_decimals(1),
    );
    medium_fee_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(burn_event))
        .unwrap();

    // Verify position state after burning all liquidity
    let position = medium_fee_pool_profiler
        .get_position(&other_address(), min_tick, max_tick)
        .expect("Position should exist");

    assert_eq!(position.liquidity, 0);
    assert_ne!(position.tokens_owed_0, 0, "tokens owed 0 should not be 0");
    assert_ne!(position.tokens_owed_1, 0, "tokens owed 1 should not be 0");
    // Fee growth snapshots should NOT be cleared when liquidity goes to 0
    assert_eq!(
        position.fee_growth_inside_0_last,
        U256::from_str("340282366920938463463374607431768211").unwrap()
    );
    assert_eq!(
        position.fee_growth_inside_1_last,
        U256::from_str("340282366920938576890830247744589365").unwrap()
    );
    assert_eq!(medium_fee_pool_profiler.analytics.total_burns, 1);
    assert_eq!(medium_fee_pool_profiler.analytics.total_fee_collects, 0);
    assert_eq!(medium_fee_pool_profiler.analytics.total_swaps, 2);
    assert_eq!(medium_fee_pool_profiler.analytics.total_mints, 2);
}

#[rstest]
fn test_mint_if_range_includes_current_price(mut uni_pool_profiler: PoolProfiler) {
    let lower_tick = PoolTick::get_min_tick(TICK_SPACING) + TICK_SPACING;
    let upper_tick = PoolTick::get_max_tick(TICK_SPACING) - TICK_SPACING;

    let mint_event = create_mint_event(lp_address(), lower_tick, upper_tick, 100);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    // This becomes an active position, and with one at init we have 2
    assert_eq!(uni_pool_profiler.get_total_active_positions(), 2);
    assert_eq!(uni_pool_profiler.get_total_inactive_positions(), 0);
    let position = uni_pool_profiler
        .get_position(&lp_address(), lower_tick, upper_tick)
        .expect("Position should exist");
    assert_eq!(position.liquidity, 100);
    assert_eq!(position.tick_lower, lower_tick);
    assert_eq!(position.tick_upper, upper_tick);
    assert_eq!(position.total_amount0_deposited, 317);
    assert_eq!(position.total_amount1_deposited, 32);
    // Both upper tick and lower ticks are initialized
    assert_eq!(
        uni_pool_profiler
            .get_tick(upper_tick)
            .unwrap()
            .liquidity_gross,
        100
    );
    assert_eq!(
        uni_pool_profiler
            .get_tick(lower_tick)
            .unwrap()
            .liquidity_gross,
        100
    );
}

#[rstest]
fn test_mint_for_min_and_max_ticks(mut uni_pool_profiler: PoolProfiler) {
    // https://github.com/Uniswap/v3-core/blob/main/test/UniswapV3Pool.spec.ts#L383
    let lower_tick = PoolTick::get_min_tick(TICK_SPACING);
    let upper_tick = PoolTick::get_max_tick(TICK_SPACING);
    let mint_event = create_mint_event(lp_address(), lower_tick, upper_tick, 10000);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    // We minted again at the same position
    assert_eq!(uni_pool_profiler.get_total_active_positions(), 1);
    assert_eq!(uni_pool_profiler.get_total_inactive_positions(), 0);

    let position = uni_pool_profiler
        .get_position(&lp_address(), lower_tick, upper_tick)
        .expect("Position should exist");
    assert_eq!(position.liquidity, 10000 + 3161);
    assert_eq!(position.tick_lower, lower_tick);
    assert_eq!(position.tick_upper, upper_tick);
    assert_eq!(position.total_amount0_deposited, 9996 + 31623);
    assert_eq!(position.total_amount1_deposited, 1000 + 3163);
    assert_eq!(position.tokens_owed_0, 0);
    assert_eq!(position.tokens_owed_1, 0);
}

#[rstest]
fn test_mint_then_burning_and_collecting(mut uni_pool_profiler: PoolProfiler) {
    // https://github.com/Uniswap/v3-core/blob/main/test/UniswapV3Pool.spec.ts#L393
    let lower_tick = PoolTick::get_min_tick(TICK_SPACING) + TICK_SPACING;
    let upper_tick = PoolTick::get_max_tick(TICK_SPACING) - TICK_SPACING;

    let mint_event = create_mint_event(lp_address(), lower_tick, upper_tick, 100);
    let burn_event = create_burn_event(lp_address(), lower_tick, upper_tick, 100);
    let collect_event = create_collect_event(lower_tick, upper_tick, u128::MAX, u128::MAX);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(burn_event))
        .unwrap();
    uni_pool_profiler
        .process(&DexPoolData::FeeCollect(collect_event))
        .unwrap();

    // After collect, position should be cleaned up since it's completely empty
    assert!(
        uni_pool_profiler
            .get_position(&lp_address(), lower_tick, upper_tick)
            .is_none(),
        "Position should be cleaned up after collecting all fees"
    );

    // Verify position is no longer counted
    assert_eq!(uni_pool_profiler.get_total_active_positions(), 1); // Only init position
    assert_eq!(uni_pool_profiler.get_total_inactive_positions(), 0); // Cleaned up
}

#[rstest]
fn test_mint_below_current_price_when_token1_only_changed(mut uni_pool_profiler: PoolProfiler) {
    // https://github.com/Uniswap/v3-core/blob/main/test/UniswapV3Pool.spec.ts#L427
    let lower_tick = -46080;
    let upper_tick = -23040;
    let liquidity = 10000;
    let mint_event = create_mint_event(lp_address(), lower_tick, upper_tick, liquidity);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    // This position is not active right now because the current tick is -23028
    assert_eq!(uni_pool_profiler.get_total_active_positions(), 1);
    assert_eq!(uni_pool_profiler.get_total_inactive_positions(), 1);
    let position = uni_pool_profiler
        .get_position(&lp_address(), lower_tick, upper_tick)
        .expect("Position should exist");
    assert_eq!(position.liquidity, liquidity);
    assert_eq!(position.tick_lower, lower_tick);
    assert_eq!(position.tick_upper, upper_tick);
    assert_eq!(position.total_amount0_deposited, 0);
    assert_eq!(position.total_amount1_deposited, 2162);
    assert_eq!(position.tokens_owed_0, 0);
    assert_eq!(position.tokens_owed_1, 0);
}

#[rstest]
fn test_mint_below_current_price_when_really_high_leverage(mut uni_pool_profiler: PoolProfiler) {
    // https://github.com/Uniswap/v3-core/blob/main/test/UniswapV3Pool.spec.ts#L435
    let lower_tick = PoolTick::get_min_tick(TICK_SPACING);
    let upper_tick = lower_tick + TICK_SPACING;
    let liquidity = U256::from(2_u128).pow(U256::from(102_u128)).to::<u128>();

    let mint_event = create_mint_event(lp_address(), lower_tick, upper_tick, liquidity);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    // This position is not active right now because the current tick is -23028
    assert_eq!(uni_pool_profiler.get_total_active_positions(), 1);
    assert_eq!(uni_pool_profiler.get_total_inactive_positions(), 1);
    let position = uni_pool_profiler
        .get_position(&lp_address(), lower_tick, upper_tick)
        .expect("Position should exist");
    assert_eq!(position.liquidity, liquidity);
    assert_eq!(position.tick_lower, lower_tick);
    assert_eq!(position.tick_upper, upper_tick);
    assert_eq!(position.total_amount0_deposited, 0);
    assert_eq!(position.total_amount1_deposited, 828_011_520);
    assert_eq!(position.tokens_owed_0, 0);
    assert_eq!(position.tokens_owed_1, 0);
}

#[rstest]
fn test_if_mint_below_current_price_works_after_burn_and_fee_collect(
    mut uni_pool_profiler: PoolProfiler,
) {
    // https://github.com/Uniswap/v3-core/blob/main/test/UniswapV3Pool.spec.ts#L450
    let lower_tick = -46080;
    let upper_tick = -46020;
    let liquidity = 10000;
    let mint_event = create_mint_event(lp_address(), lower_tick, upper_tick, liquidity);
    let burn_event = create_burn_event(lp_address(), lower_tick, upper_tick, 10000);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(burn_event))
        .unwrap();

    assert_eq!(uni_pool_profiler.get_total_active_positions(), 1);
    assert_eq!(uni_pool_profiler.get_total_inactive_positions(), 1);

    // Inspect the state before collecting
    if let Some(position) = uni_pool_profiler.get_position(&lp_address(), lower_tick, upper_tick) {
        assert_eq!(position.liquidity, 0);
        assert_eq!(position.total_amount0_deposited, 0);
        assert_eq!(position.total_amount1_deposited, 4);
        assert_eq!(position.tokens_owed_0, 0);
        assert_eq!(position.tokens_owed_1, 3);
        assert_eq!(position.total_amount0_collected, 0);
        assert_eq!(position.total_amount1_collected, 0);
    } else {
        panic!("Position should exist");
    }

    let collect_event = create_collect_event(lower_tick, upper_tick, u128::MAX, u128::MAX);
    uni_pool_profiler
        .process(&DexPoolData::FeeCollect(collect_event))
        .unwrap();

    // After collect, position should be cleaned up since it's completely empty
    assert!(
        uni_pool_profiler
            .get_position(&lp_address(), lower_tick, upper_tick)
            .is_none(),
        "Position should be cleaned up after collecting all fees"
    );

    // Verify position is no longer counted
    assert_eq!(uni_pool_profiler.get_total_active_positions(), 1); // Only init position
    assert_eq!(uni_pool_profiler.get_total_inactive_positions(), 0); // Cleaned up
}

#[rstest]
fn test_collect_with_invalid_ticks_does_not_panic(mut uni_pool_profiler: PoolProfiler) {
    let min_tick = PoolTick::get_min_tick(TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(TICK_SPACING);

    let initial_position = uni_pool_profiler
        .get_position(&lp_address(), min_tick, max_tick)
        .expect("Position should exist");
    let initial_tokens_owed_0 = initial_position.tokens_owed_0;

    // Collect with invalid ticks (tick_lower > tick_upper) should not panic
    let invalid_collect = create_collect_event(100, 50, 1000, 1000);
    let result = uni_pool_profiler.process(&DexPoolData::FeeCollect(invalid_collect));
    assert!(result.is_ok());

    // Verify valid position remains unchanged
    let position_after = uni_pool_profiler
        .get_position(&lp_address(), min_tick, max_tick)
        .expect("Position should still exist");
    assert_eq!(position_after.tokens_owed_0, initial_tokens_owed_0);
}

#[rstest]
fn test_collect_works_with_multiple_lps(mut empty_low_fee_pool_profiler: PoolProfiler) {
    // https://github.com/Uniswap/v3-core/blob/main/test/UniswapV3Pool.spec.ts#L944
    const LOW_FEE_TICK_SPACING: i32 = 10;
    let min_tick = PoolTick::get_min_tick(LOW_FEE_TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(LOW_FEE_TICK_SPACING);

    // Mint position 1 at full range (minTick, maxTick) with 1e18 liquidity
    let mint_event1 = create_mint_event(lp_address(), min_tick, max_tick, expand_to_18_decimals(1));
    empty_low_fee_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event1))
        .unwrap();

    // Mint position 2 at narrower range (minTick + tickSpacing, maxTick - tickSpacing) with 2e18 liquidity
    let mint_event2 = create_mint_event(
        lp_address(),
        min_tick + LOW_FEE_TICK_SPACING,
        max_tick - LOW_FEE_TICK_SPACING,
        expand_to_18_decimals(2),
    );
    empty_low_fee_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event2))
        .unwrap();

    // Execute swap: 1e18 token0 for token1
    empty_low_fee_pool_profiler.apply_swap_quote(
        &empty_low_fee_pool_profiler
            .swap_exact_in(U256::from(expand_to_18_decimals(1)), true, None)
            .unwrap(),
    );

    // "Poke" positions by burning 0 liquidity to update fee accounting
    let burn_event1 = create_burn_event(lp_address(), min_tick, max_tick, 0);
    empty_low_fee_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(burn_event1))
        .unwrap();

    let burn_event2 = create_burn_event(
        lp_address(),
        min_tick + LOW_FEE_TICK_SPACING,
        max_tick - LOW_FEE_TICK_SPACING,
        0,
    );
    empty_low_fee_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(burn_event2))
        .unwrap();

    // Check tokens owed for both positions
    let position0 = empty_low_fee_pool_profiler
        .get_position(&lp_address(), min_tick, max_tick)
        .expect("Position 0 should exist");

    let position1 = empty_low_fee_pool_profiler
        .get_position(
            &lp_address(),
            min_tick + LOW_FEE_TICK_SPACING,
            max_tick - LOW_FEE_TICK_SPACING,
        )
        .expect("Position 1 should exist");

    // Position 0 (full range, 1e18 liquidity) should get 1/3 of fees
    assert_eq!(position0.tokens_owed_0, 166_666_666_666_667);
    // Position 1 (narrower range, 2e18 liquidity) should get 2/3 of fees
    assert_eq!(position1.tokens_owed_0, 333_333_333_333_334);
}

#[rstest]
fn test_fee_growth_just_before_cap_binds(mut empty_low_fee_pool_profiler: PoolProfiler) {
    // https://github.com/Uniswap/v3-core/blob/main/test/UniswapV3Pool.spec.ts#L974
    const LOW_FEE_TICK_SPACING: i32 = 10;
    let min_tick = PoolTick::get_min_tick(LOW_FEE_TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(LOW_FEE_TICK_SPACING);

    // Mint 1e18 liquidity
    let mint_event = create_mint_event(lp_address(), min_tick, max_tick, expand_to_18_decimals(1));
    empty_low_fee_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    // Magic number: (2^128 - 1) * 2^128 / 1e18
    // This value will result in tokensOwed = MaxUint128 - 1
    let magic_number =
        U256::from_str("115792089237316195423570985008687907852929702298719625575994").unwrap();

    // Set fee growth to magic number
    empty_low_fee_pool_profiler.set_fee_growth_global(magic_number, U256::ZERO);

    // "Poke" position by burning 0 liquidity to update fee accounting
    let burn_event = create_burn_event(lp_address(), min_tick, max_tick, 0);
    empty_low_fee_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(burn_event))
        .unwrap();

    let position = empty_low_fee_pool_profiler
        .get_position(&lp_address(), min_tick, max_tick)
        .expect("Position should exist");

    // tokens_owed_0 should be MaxUint128 - 1
    assert_eq!(position.tokens_owed_0, u128::MAX - 1);
    assert_eq!(position.tokens_owed_1, 0);
}

#[rstest]
fn test_fee_growth_just_after_cap_binds(mut empty_low_fee_pool_profiler: PoolProfiler) {
    // https://github.com/Uniswap/v3-core/blob/main/test/UniswapV3Pool.spec.ts#L984
    const LOW_FEE_TICK_SPACING: i32 = 10;
    let min_tick = PoolTick::get_min_tick(LOW_FEE_TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(LOW_FEE_TICK_SPACING);

    // Mint 1e18 liquidity
    let mint_event = create_mint_event(lp_address(), min_tick, max_tick, expand_to_18_decimals(1));
    empty_low_fee_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    // Magic number + 1: This will cap at MaxUint128
    let magic_number =
        U256::from_str("115792089237316195423570985008687907852929702298719625575995").unwrap();

    // Set fee growth to magic number + 1
    empty_low_fee_pool_profiler.set_fee_growth_global(magic_number, U256::ZERO);

    // "Poke" position by burning 0 liquidity
    let burn_event = create_burn_event(lp_address(), min_tick, max_tick, 0);
    empty_low_fee_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(burn_event))
        .unwrap();

    let position = empty_low_fee_pool_profiler
        .get_position(&lp_address(), min_tick, max_tick)
        .expect("Position should exist");

    // tokens_owed_0 should be capped at MaxUint128
    assert_eq!(position.tokens_owed_0, u128::MAX);
    assert_eq!(position.tokens_owed_1, 0);
}

#[rstest]
fn test_fee_growth_well_after_cap_binds(mut empty_low_fee_pool_profiler: PoolProfiler) {
    // https://github.com/Uniswap/v3-core/blob/main/test/UniswapV3Pool.spec.ts#L994
    const LOW_FEE_TICK_SPACING: i32 = 10;
    let min_tick = PoolTick::get_min_tick(LOW_FEE_TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(LOW_FEE_TICK_SPACING);

    // Mint 1e18 liquidity
    let mint_event = create_mint_event(lp_address(), min_tick, max_tick, expand_to_18_decimals(1));
    empty_low_fee_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    // Set fee growth to MaxUint256
    empty_low_fee_pool_profiler.set_fee_growth_global(U256::MAX, U256::ZERO);

    // "Poke" position by burning 0 liquidity
    let burn_event = create_burn_event(lp_address(), min_tick, max_tick, 0);
    empty_low_fee_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(burn_event))
        .unwrap();

    let position = empty_low_fee_pool_profiler
        .get_position(&lp_address(), min_tick, max_tick)
        .expect("Position should exist");

    // tokens_owed_0 should still be capped at MaxUint128
    assert_eq!(position.tokens_owed_0, u128::MAX);
    assert_eq!(position.tokens_owed_1, 0);
}

#[rstest]
fn test_fee_growth_wrap_accrues_from_high_position_snapshot(
    mut empty_low_fee_pool_profiler: PoolProfiler,
) {
    const LOW_FEE_TICK_SPACING: i32 = 10;
    let min_tick = PoolTick::get_min_tick(LOW_FEE_TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(LOW_FEE_TICK_SPACING);
    let liquidity = 1;

    let mint_event = create_mint_event(lp_address(), min_tick, max_tick, liquidity);
    empty_low_fee_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    let fee_growth_before_wrap = U256::MAX - Q128 * U256::from(2);
    empty_low_fee_pool_profiler.set_fee_growth_global(fee_growth_before_wrap, U256::ZERO);

    let burn_event = create_burn_event(lp_address(), min_tick, max_tick, 0);
    empty_low_fee_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(burn_event))
        .unwrap();

    empty_low_fee_pool_profiler
        .process(&DexPoolData::FeeCollect(create_collect_event(
            min_tick,
            max_tick,
            u128::MAX,
            u128::MAX,
        )))
        .unwrap();
    assert_eq!(
        empty_low_fee_pool_profiler
            .get_position(&lp_address(), min_tick, max_tick)
            .expect("Position should exist")
            .tokens_owed_0,
        0
    );

    let fee_growth_global_before = empty_low_fee_pool_profiler.state.fee_growth_global_0;
    empty_low_fee_pool_profiler
        .process(&DexPoolData::Flash(create_flash_event(
            U256::from(3),
            U256::ZERO,
        )))
        .unwrap();
    let fee_growth_global_after = empty_low_fee_pool_profiler.state.fee_growth_global_0;
    assert!(fee_growth_global_after < fee_growth_global_before);

    let fee_growth_delta = fee_growth_global_after.wrapping_sub(fee_growth_global_before);
    assert_ne!(fee_growth_delta, U256::ZERO);
    let expected_tokens_owed =
        FullMath::mul_div(fee_growth_delta, U256::from(liquidity), Q128).unwrap();
    assert_eq!(expected_tokens_owed, U256::from(3));

    empty_low_fee_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(create_burn_event(
            lp_address(),
            min_tick,
            max_tick,
            0,
        )))
        .unwrap();

    let position = empty_low_fee_pool_profiler
        .get_position(&lp_address(), min_tick, max_tick)
        .expect("Position should exist");

    assert_eq!(
        position.tokens_owed_0, 3,
        "wrapped fee growth should accrue token0 fees"
    );
    assert_eq!(
        position.fee_growth_inside_0_last, fee_growth_global_after,
        "position should snapshot wrapped fee growth"
    );
}

#[rstest]
fn test_overflow_boundary_token0(mut empty_low_fee_pool_profiler: PoolProfiler) {
    // https://github.com/Uniswap/v3-core/blob/main/test/UniswapV3Pool.spec.ts#L1012
    const LOW_FEE_TICK_SPACING: i32 = 10;
    let min_tick = PoolTick::get_min_tick(LOW_FEE_TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(LOW_FEE_TICK_SPACING);

    // Set fee growth to MaxUint256 for both tokens (simulating overflow condition)
    empty_low_fee_pool_profiler.set_fee_growth_global(U256::MAX, U256::MAX);

    // Mint 10e18 liquidity
    let mint_event = create_mint_event(lp_address(), min_tick, max_tick, expand_to_18_decimals(10));
    empty_low_fee_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    // Swap 1e18 token0 for token1
    empty_low_fee_pool_profiler.apply_swap_quote(
        &empty_low_fee_pool_profiler
            .swap_exact_in(U256::from(expand_to_18_decimals(1)), true, None)
            .unwrap(),
    );

    // "Poke" position by burning 0 liquidity to update fee accounting
    let burn_event = create_burn_event(lp_address(), min_tick, max_tick, 0);
    empty_low_fee_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(burn_event))
        .unwrap();

    let position = empty_low_fee_pool_profiler
        .get_position(&lp_address(), min_tick, max_tick)
        .expect("Position should exist");

    // When fee_growth wraps around from MaxUint256, the underflow-safe calculation
    // should still correctly compute fees
    assert_eq!(position.tokens_owed_0, 499_999_999_999_999);
    assert_eq!(position.tokens_owed_1, 0);
}

#[rstest]
fn test_overflow_boundary_token1(mut empty_low_fee_pool_profiler: PoolProfiler) {
    // https://github.com/Uniswap/v3-core/blob/main/test/UniswapV3Pool.spec.ts#L1024
    const LOW_FEE_TICK_SPACING: i32 = 10;
    let min_tick = PoolTick::get_min_tick(LOW_FEE_TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(LOW_FEE_TICK_SPACING);

    // Set fee growth to MaxUint256 for both tokens
    empty_low_fee_pool_profiler.set_fee_growth_global(U256::MAX, U256::MAX);

    // Mint 10e18 liquidity
    let mint_event = create_mint_event(lp_address(), min_tick, max_tick, expand_to_18_decimals(10));
    empty_low_fee_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    // Swap 1e18 token1 for token0
    empty_low_fee_pool_profiler.apply_swap_quote(
        &empty_low_fee_pool_profiler
            .swap_exact_in(U256::from(expand_to_18_decimals(1)), false, None)
            .unwrap(),
    );

    // "Poke" position by burning 0 liquidity
    let burn_event = create_burn_event(lp_address(), min_tick, max_tick, 0);
    empty_low_fee_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(burn_event))
        .unwrap();

    let position = empty_low_fee_pool_profiler
        .get_position(&lp_address(), min_tick, max_tick)
        .expect("Position should exist");

    assert_eq!(position.tokens_owed_0, 0);
    assert_eq!(position.tokens_owed_1, 499_999_999_999_999);
}

#[rstest]
fn test_overflow_boundary_token0_and_token1(mut empty_low_fee_pool_profiler: PoolProfiler) {
    // https://github.com/Uniswap/v3-core/blob/main/test/UniswapV3Pool.spec.ts#L1036
    const LOW_FEE_TICK_SPACING: i32 = 10;
    let min_tick = PoolTick::get_min_tick(LOW_FEE_TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(LOW_FEE_TICK_SPACING);

    // Set fee growth to MaxUint256 for both tokens
    empty_low_fee_pool_profiler.set_fee_growth_global(U256::MAX, U256::MAX);

    // Mint 10e18 liquidity
    let mint_event = create_mint_event(lp_address(), min_tick, max_tick, expand_to_18_decimals(10));
    empty_low_fee_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    // Swap 1e18 token0 for token1
    empty_low_fee_pool_profiler.apply_swap_quote(
        &empty_low_fee_pool_profiler
            .swap_exact_in(U256::from(expand_to_18_decimals(1)), true, None)
            .unwrap(),
    );

    // Swap 1e18 token1 for token0
    empty_low_fee_pool_profiler.apply_swap_quote(
        &empty_low_fee_pool_profiler
            .swap_exact_in(U256::from(expand_to_18_decimals(1)), false, None)
            .unwrap(),
    );
    // "Poke" position by burning 0 liquidity
    let burn_event = create_burn_event(lp_address(), min_tick, max_tick, 0);
    empty_low_fee_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(burn_event))
        .unwrap();

    let position = empty_low_fee_pool_profiler
        .get_position(&lp_address(), min_tick, max_tick)
        .expect("Position should exist");

    // Both tokens should have fees from their respective swaps
    assert_eq!(position.tokens_owed_0, 499_999_999_999_999);
    assert_eq!(position.tokens_owed_1, 500_000_000_000_000);
}

#[rstest]
fn test_flash_increases_fee_growth_by_expected_amount(mut medium_fee_pool_profiler: PoolProfiler) {
    // https://github.com/Uniswap/v3-core/blob/main/test/UniswapV3Pool.spec.ts#L1463
    let _flash_event = medium_fee_pool_profiler
        .execute_flash(
            user_address(),
            other_address(),
            create_block_position(),
            U256::from(1001_u32),
            U256::from(2002_u32),
        )
        .unwrap();

    // BigNumber.from(4).mul(BigNumber.from(2).pow(128)).div(expandTo18Decimals(2))
    let expected_fee_growth_0 = (U256::from(4) * U256::from(2).pow(U256::from(128)))
        .div(U256::from(expand_to_18_decimals(2)));
    let expected_fee_growth_1 = (U256::from(7) * U256::from(2).pow(U256::from(128)))
        .div(U256::from(expand_to_18_decimals(2)));

    assert_eq!(
        medium_fee_pool_profiler.state.fee_growth_global_0, expected_fee_growth_0,
        "Fee growth global 0 mismatch"
    );
    assert_eq!(
        medium_fee_pool_profiler.state.fee_growth_global_1, expected_fee_growth_1,
        "Fee growth global 1 mismatch"
    );
    assert_eq!(medium_fee_pool_profiler.analytics.total_flashes, 1);
}

#[rstest]
fn test_swap_crossing_tick_down_activates_position(mut uni_pool_profiler: PoolProfiler) {
    // Initial state: current tick is -23028, liquidity is 3161
    let initial_liquidity = uni_pool_profiler.get_active_liquidity();
    let initial_tick = uni_pool_profiler.state.current_tick;
    assert_eq!(initial_liquidity, 3161);
    assert_eq!(initial_tick, -23028);

    // Mint a position that extends from below current price to MAX_TICK
    // Position range: [-23040, MAX_TICK] - upper tick at max ensures swap won't exit the position
    // Tick spacing is 60, so ticks must be multiples of 60
    let upper_tick = -23040; // Just below current tick -23028
    let lower_tick = PoolTick::get_min_tick(TICK_SPACING);
    let position_liquidity = 50000_u128;

    let mint_event = create_mint_event(lp_address(), lower_tick, upper_tick, position_liquidity);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    // Position is inactive (current tick -23028 is below upper tick -23040), so active liquidity unchanged
    assert_eq!(uni_pool_profiler.get_active_liquidity(), initial_liquidity);
    assert_eq!(uni_pool_profiler.get_total_active_positions(), 1);
    assert_eq!(uni_pool_profiler.get_total_inactive_positions(), 1);

    // Liquidity utilization before swap: active (3161) / total (3161 + 50000) = ~5.95%
    assert_eq!(uni_pool_profiler.get_total_liquidity(), U256::from(53161));
    let utilization_before = 3161.0 / 53161.0;
    assert!((uni_pool_profiler.liquidity_utilization_rate() - utilization_before).abs() < 1e-6);

    // Execute swap: token0 for token1 to move price down into the position range
    let amount0_in = U256::from(expand_to_18_decimals(1));
    uni_pool_profiler.apply_swap_quote(
        &uni_pool_profiler
            .swap_exact_in(amount0_in, true, None)
            .unwrap(),
    );

    // Verify price moved down past the upper tick of the position
    let new_tick = uni_pool_profiler.state.current_tick;
    assert!(
        new_tick <= upper_tick,
        "Price should have crossed to or below tick {upper_tick}, was {new_tick}"
    );

    // When crossing tick -23040 downward (cross_tick_down):
    // - liquidity_net at upper_tick is -50000 (negative, it's upper bound)
    // - We negate it: -(-50000) = +50000
    // - Active liquidity should increase by position_liquidity
    let final_liquidity = uni_pool_profiler.get_active_liquidity();
    assert_eq!(
        final_liquidity,
        initial_liquidity + position_liquidity,
        "Liquidity should increase when crossing into position range downward"
    );
    assert_eq!(
        uni_pool_profiler.get_active_liquidity(),
        uni_pool_profiler.get_total_liquidity_from_active_positions(),
        "Tick map liquidity should match sum of active positions after crossing"
    );

    // Verify the position is now active
    assert_eq!(uni_pool_profiler.get_total_active_positions(), 2);
    assert_eq!(uni_pool_profiler.get_total_inactive_positions(), 0);
}

#[rstest]
fn test_swap_crossing_tick_up_activates_position(mut uni_pool_profiler: PoolProfiler) {
    // Initial state: current tick is -23028, liquidity is 3161
    let initial_liquidity = uni_pool_profiler.get_active_liquidity();
    let initial_tick = uni_pool_profiler.state.current_tick;
    assert_eq!(initial_liquidity, 3161);
    assert_eq!(initial_tick, -23028);

    // Mint a position above current price that will become active when price moves up
    // Position range: [-22980, MAX_TICK] - upper tick at max ensures swap won't exit the position
    // Tick spacing is 60, so ticks must be multiples of 60
    let lower_tick = -22980;
    let upper_tick = PoolTick::get_max_tick(TICK_SPACING);
    let position_liquidity = 40000_u128;

    let mint_event = create_mint_event(lp_address(), lower_tick, upper_tick, position_liquidity);
    uni_pool_profiler
        .process(&DexPoolData::LiquidityUpdate(mint_event))
        .unwrap();

    // Position is inactive (below current price), so active liquidity unchanged
    assert_eq!(uni_pool_profiler.get_active_liquidity(), initial_liquidity);
    assert_eq!(uni_pool_profiler.get_total_active_positions(), 1);
    assert_eq!(uni_pool_profiler.get_total_inactive_positions(), 1);

    // Liquidity utilization before swap: active (3161) / total (3161 + 40000) = ~7.32%
    assert_eq!(uni_pool_profiler.get_total_liquidity(), U256::from(43161));
    let utilization_before = 3161.0 / 43161.0;
    assert!((uni_pool_profiler.liquidity_utilization_rate() - utilization_before).abs() < 1e-6);

    // Execute large swap: token1 for token0 to move price up, crossing tick -22980
    let amount1_in = U256::from(expand_to_18_decimals(1000));
    uni_pool_profiler.apply_swap_quote(
        &uni_pool_profiler
            .swap_exact_in(amount1_in, false, None)
            .unwrap(),
    );

    // Verify price moved up past the lower tick of the position
    let new_tick = uni_pool_profiler.state.current_tick;
    assert!(
        new_tick >= lower_tick,
        "Price should have crossed above or at tick {lower_tick}, was {new_tick}"
    );

    // When crossing tick -22980 upward (cross_tick_up):
    // - liquidity_net at lower_tick is +40000 (positive, it's lower bound)
    // - We add it directly: +40000
    // - Active liquidity should increase by position_liquidity
    let final_liquidity = uni_pool_profiler.get_active_liquidity();
    assert_eq!(
        final_liquidity,
        initial_liquidity + position_liquidity,
        "Liquidity should increase when crossing into position range upward"
    );
    assert_eq!(
        uni_pool_profiler.get_active_liquidity(),
        uni_pool_profiler.get_total_liquidity_from_active_positions(),
        "Tick map liquidity should match sum of active positions after crossing"
    );

    // Verify the position is now active
    assert_eq!(uni_pool_profiler.get_total_active_positions(), 2);
    assert_eq!(uni_pool_profiler.get_total_inactive_positions(), 0);
    assert_eq!(uni_pool_profiler.analytics.total_mints, 2);
    assert_eq!(uni_pool_profiler.analytics.total_burns, 0);
    assert_eq!(uni_pool_profiler.analytics.total_swaps, 1);
    assert_eq!(uni_pool_profiler.analytics.total_fee_collects, 0);
}

// https://github.com/Uniswap/v3-core/blob/main/test/UniswapV3Pool.swaps.spec.ts

#[derive(Clone, Debug)]
struct Position {
    tick_lower: i32,
    tick_upper: i32,
    liquidity: u128,
}

#[derive(Debug)]
struct PoolTestCase {
    tick_spacing: i32,
    fee_amount: u32,
    starting_price: U160,
    positions: Vec<Position>,
    tests: Vec<(SwapTestCase, ExpectedSwapResult)>,
}

#[derive(Clone, Copy, Debug)]
pub enum SwapTestCase {
    SwapExact0For1 {
        amount0: U256,
        sqrt_price_limit: Option<U160>,
    },
    SwapExact1For0 {
        amount1: U256,
        sqrt_price_limit: Option<U160>,
    },
    Swap0ForExact1 {
        amount1: U256,
        sqrt_price_limit: Option<U160>,
    },
    Swap1ForExact0 {
        amount0: U256,
        sqrt_price_limit: Option<U160>,
    },
    SwapToLowerPrice {
        sqrt_price_limit: U160,
    },
    SwapToHigherPrice {
        sqrt_price_limit: U160,
    },
}

#[derive(Debug)]
struct ExpectedSwapResult {
    amount0_before: U256,
    amount0_delta: I256,
    amount1_before: U256,
    amount1_delta: I256,
    pool_price_before: String,
    pool_price_after: String,
    tick_after: i32,
    tick_before: i32,
    fee_growth_global_0: U256,
    fee_growth_global_1: U256,
    execution_price: String,
}

fn quote_swap(pool_profiler: &PoolProfiler, test: SwapTestCase) -> anyhow::Result<SwapQuote> {
    match test {
        SwapTestCase::SwapExact0For1 {
            amount0,
            sqrt_price_limit,
        } => pool_profiler.swap_exact_in(amount0, true, sqrt_price_limit),
        SwapTestCase::SwapExact1For0 {
            amount1,
            sqrt_price_limit,
        } => pool_profiler.swap_exact_in(amount1, false, sqrt_price_limit),
        SwapTestCase::Swap0ForExact1 {
            amount1,
            sqrt_price_limit,
        } => pool_profiler.swap_exact_out(amount1, true, sqrt_price_limit),
        SwapTestCase::Swap1ForExact0 {
            amount0,
            sqrt_price_limit,
        } => pool_profiler.swap_exact_out(amount0, false, sqrt_price_limit),
        SwapTestCase::SwapToLowerPrice { sqrt_price_limit } => {
            pool_profiler.swap_to_lower_sqrt_price(sqrt_price_limit)
        }
        SwapTestCase::SwapToHigherPrice { sqrt_price_limit } => {
            pool_profiler.swap_to_higher_sqrt_price(sqrt_price_limit)
        }
    }
}

// Fee amount constants matching Uniswap V3
const FEE_HIGH: u32 = 10000;

// Tick spacing constants
const TICK_SPACING_HIGH: i32 = 200;

// Define test pool configurations

fn pool_high_fee_1on1_price_2e18_max_liquidity() -> PoolTestCase {
    PoolTestCase {
        tick_spacing: TICK_SPACING_HIGH,
        fee_amount: FEE_HIGH,
        starting_price: encode_sqrt_ratio_x96(1, 1),
        positions: vec![Position {
            tick_lower: PoolTick::get_min_tick(TICK_SPACING_HIGH),
            tick_upper: PoolTick::get_max_tick(TICK_SPACING_HIGH),
            liquidity: expand_to_18_decimals(2),
        }],
        tests: vec![
            (
                swap_exact_0_for_1_small_amount(),
                ExpectedSwapResult {
                    amount0_before: U256::from_str("2000000000000000000").unwrap(),
                    amount1_before: U256::from_str("2000000000000000000").unwrap(),
                    amount0_delta: I256::from_str("1000").unwrap(),
                    amount1_delta: I256::from_str("-989").unwrap(),
                    execution_price: "0.989".to_string(),
                    fee_growth_global_0: U256::from_str("1701411834604692317316").unwrap(),
                    fee_growth_global_1: U256::ZERO,
                    pool_price_before: "1.0000".to_string(),
                    pool_price_after: "1.0000".to_string(),
                    tick_before: 0,
                    tick_after: -1,
                },
            ),
            (
                swap_exact_1_for_0_small_amount(),
                ExpectedSwapResult {
                    amount0_before: U256::from_str("2000000000000000000").unwrap(),
                    amount1_before: U256::from_str("2000000000000000000").unwrap(),
                    amount0_delta: I256::from_str("-989").unwrap(),
                    amount1_delta: I256::from_str("1000").unwrap(),
                    execution_price: "1.01112".to_string(),
                    fee_growth_global_0: U256::ZERO,
                    fee_growth_global_1: U256::from_str("1701411834604692317316").unwrap(),
                    pool_price_before: "1.0000".to_string(),
                    pool_price_after: "1.0000".to_string(),
                    tick_before: 0,
                    tick_after: 0,
                },
            ),
            (
                swap_exact_0_for_1_1e18(),
                ExpectedSwapResult {
                    amount0_before: U256::from_str("2000000000000000000").unwrap(),
                    amount0_delta: I256::from_str("1000000000000000000").unwrap(),
                    amount1_before: U256::from_str("2000000000000000000").unwrap(),
                    amount1_delta: I256::from_str("-662207357859531772").unwrap(),
                    execution_price: "0.6622".to_string(),
                    fee_growth_global_0: U256::from_str("1701411834604692317316873037158841057")
                        .unwrap(),
                    fee_growth_global_1: U256::ZERO,
                    pool_price_before: "1.0000".to_string(),
                    pool_price_after: "0.4474".to_string(),
                    tick_before: 0,
                    tick_after: -8043,
                },
            ),
            (
                swap_exact_1_for_0_1e18(),
                ExpectedSwapResult {
                    amount0_before: U256::from_str("2000000000000000000").unwrap(),
                    amount1_before: U256::from_str("2000000000000000000").unwrap(),
                    amount0_delta: I256::from_str("-662207357859531772").unwrap(),
                    amount1_delta: I256::from_str("1000000000000000000").unwrap(),
                    execution_price: "1.5101".to_string(),
                    fee_growth_global_0: U256::ZERO,
                    fee_growth_global_1: U256::from_str("1701411834604692317316873037158841057")
                        .unwrap(),
                    pool_price_before: "1.0000".to_string(),
                    pool_price_after: "2.2350".to_string(),
                    tick_before: 0,
                    tick_after: 8042,
                },
            ),
            (
                swap_0_for_exact_1_1e18(),
                ExpectedSwapResult {
                    amount0_before: U256::from_str("2000000000000000000").unwrap(),
                    amount1_before: U256::from_str("2000000000000000000").unwrap(),
                    amount0_delta: I256::from_str("2020202020202020203").unwrap(),
                    amount1_delta: I256::from_str("-1000000000000000000").unwrap(),
                    execution_price: "0.49499".to_string(),
                    fee_growth_global_0: U256::from_str("3437195625464025050172418213103875650")
                        .unwrap(),
                    fee_growth_global_1: U256::ZERO,
                    pool_price_before: "1.0000".to_string(),
                    pool_price_after: "0.2500".to_string(),
                    tick_before: 0,
                    tick_after: -13864,
                },
            ),
            (
                swap_1_for_exact_0_1e18(),
                ExpectedSwapResult {
                    amount0_before: U256::from_str("2000000000000000000").unwrap(),
                    amount1_before: U256::from_str("2000000000000000000").unwrap(),
                    amount0_delta: I256::from_str("-1000000000000000000").unwrap(),
                    amount1_delta: I256::from_str("2020202020202020203").unwrap(),
                    execution_price: "2.0202".to_string(),
                    fee_growth_global_0: U256::ZERO,
                    fee_growth_global_1: U256::from_str("3437195625464025050172418213103875650")
                        .unwrap(),
                    pool_price_before: "1.0000".to_string(),
                    pool_price_after: "4.0000".to_string(),
                    tick_before: 0,
                    tick_after: 13863,
                },
            ),
            (
                swap_exact_0_for_1_1e18_to_price_0_5(),
                ExpectedSwapResult {
                    amount0_before: U256::from_str("2000000000000000000").unwrap(),
                    amount1_before: U256::from_str("2000000000000000000").unwrap(),
                    amount0_delta: I256::from_str("836795075501202120").unwrap(),
                    amount1_delta: I256::from_str("-585786437626904951").unwrap(),
                    execution_price: "0.70003".to_string(),
                    fee_growth_global_0: U256::from_str("1423733044596672457631004491657125052")
                        .unwrap(),
                    fee_growth_global_1: U256::ZERO,
                    pool_price_before: "1.0000".to_string(),
                    pool_price_after: "0.5000".to_string(),
                    tick_before: 0,
                    tick_after: -6932,
                },
            ),
            (
                swap_exact_1_for_0_1e18_to_price_2(),
                ExpectedSwapResult {
                    amount0_before: U256::from_str("2000000000000000000").unwrap(),
                    amount1_before: U256::from_str("2000000000000000000").unwrap(),
                    amount0_delta: I256::from_str("-585786437626904951").unwrap(),
                    amount1_delta: I256::from_str("836795075501202120").unwrap(),
                    execution_price: "1.42849".to_string(),
                    fee_growth_global_0: U256::ZERO,
                    fee_growth_global_1: U256::from_str("1423733044596672457631004491657125052")
                        .unwrap(),
                    pool_price_before: "1.0000".to_string(),
                    pool_price_after: "2.0000".to_string(),
                    tick_before: 0,
                    tick_after: 6931,
                },
            ),
            (
                swap_0_for_exact_1_small_amount(),
                ExpectedSwapResult {
                    amount0_before: U256::from_str("2000000000000000000").unwrap(),
                    amount1_before: U256::from_str("2000000000000000000").unwrap(),
                    amount0_delta: I256::from_str("1012").unwrap(),
                    amount1_delta: I256::from_str("-1000").unwrap(),
                    execution_price: "0.98814".to_string(),
                    fee_growth_global_0: U256::from_str("1871553018065161549048").unwrap(),
                    fee_growth_global_1: U256::ZERO,
                    pool_price_before: "1.0000".to_string(),
                    pool_price_after: "1.0000".to_string(),
                    tick_before: 0,
                    tick_after: -1,
                },
            ),
            (
                swap_1_for_exact_0_small_amount(),
                ExpectedSwapResult {
                    amount0_before: U256::from_str("2000000000000000000").unwrap(),
                    amount1_before: U256::from_str("2000000000000000000").unwrap(),
                    amount0_delta: I256::from_str("-1000").unwrap(),
                    amount1_delta: I256::from_str("1012").unwrap(),
                    execution_price: "1.012".to_string(),
                    fee_growth_global_0: U256::ZERO,
                    fee_growth_global_1: U256::from_str("1871553018065161549048").unwrap(),
                    pool_price_before: "1.0000".to_string(),
                    pool_price_after: "1.0000".to_string(),
                    tick_before: 0,
                    tick_after: 0,
                },
            ),
            (
                swap_to_lower_price_0_4(),
                ExpectedSwapResult {
                    amount0_before: U256::from_str("2000000000000000000").unwrap(),
                    amount1_before: U256::from_str("2000000000000000000").unwrap(),
                    amount0_delta: I256::from_str("1174017838553918518").unwrap(),
                    amount1_delta: I256::from_str("-735088935932648267").unwrap(),
                    execution_price: "0.62613".to_string(),
                    fee_growth_global_0: U256::from_str("1997487844552658120479227965844634309")
                        .unwrap(),
                    fee_growth_global_1: U256::ZERO,
                    pool_price_before: "1.0000".to_string(),
                    pool_price_after: "0.4000".to_string(),
                    tick_before: 0,
                    tick_after: -9164,
                },
            ),
            (
                swap_to_higher_price_2_5(),
                ExpectedSwapResult {
                    amount0_before: U256::from_str("2000000000000000000").unwrap(),
                    amount1_before: U256::from_str("2000000000000000000").unwrap(),
                    amount0_delta: I256::from_str("-735088935932648267").unwrap(),
                    amount1_delta: I256::from_str("1174017838553918518").unwrap(),
                    execution_price: "1.5971".to_string(),
                    fee_growth_global_0: U256::ZERO,
                    fee_growth_global_1: U256::from_str("1997487844552658120479227965844634309")
                        .unwrap(),
                    pool_price_before: "1.0000".to_string(),
                    pool_price_after: "2.5000".to_string(),
                    tick_before: 0,
                    tick_after: 9163,
                },
            ),
        ],
    }
}

/// Swap exactly 1.0000 token0 for token1
fn swap_exact_0_for_1_1e18() -> SwapTestCase {
    SwapTestCase::SwapExact0For1 {
        amount0: U256::from(expand_to_18_decimals(1)),
        sqrt_price_limit: None,
    }
}

/// Swap exactly 0.0000000000000010000 token0 for token1
fn swap_exact_0_for_1_small_amount() -> SwapTestCase {
    SwapTestCase::SwapExact0For1 {
        amount0: U256::from(1000),
        sqrt_price_limit: None,
    }
}

/// Swap exactly 0.0000000000000010000 token1 for token0
fn swap_exact_1_for_0_small_amount() -> SwapTestCase {
    SwapTestCase::SwapExact1For0 {
        amount1: U256::from(1000),
        sqrt_price_limit: None,
    }
}

/// Swap exactly 1.0000 token1 for token0
fn swap_exact_1_for_0_1e18() -> SwapTestCase {
    SwapTestCase::SwapExact1For0 {
        amount1: U256::from(expand_to_18_decimals(1)),
        sqrt_price_limit: None,
    }
}

/// Swap token0 for exactly 1.0000 token1
fn swap_0_for_exact_1_1e18() -> SwapTestCase {
    SwapTestCase::Swap0ForExact1 {
        amount1: U256::from(expand_to_18_decimals(1)),
        sqrt_price_limit: None,
    }
}

/// Swap token1 for exactly 1.0000 token0
fn swap_1_for_exact_0_1e18() -> SwapTestCase {
    SwapTestCase::Swap1ForExact0 {
        amount0: U256::from(expand_to_18_decimals(1)),
        sqrt_price_limit: None,
    }
}

/// Swap exactly 1.0000 token0 for token1 to price 0.50000
fn swap_exact_0_for_1_1e18_to_price_0_5() -> SwapTestCase {
    SwapTestCase::SwapExact0For1 {
        amount0: U256::from(expand_to_18_decimals(1)),
        sqrt_price_limit: Some(encode_sqrt_ratio_x96(50, 100)),
    }
}

/// Swap exactly 1.0000 token1 for token0 to price 2.0000
fn swap_exact_1_for_0_1e18_to_price_2() -> SwapTestCase {
    SwapTestCase::SwapExact1For0 {
        amount1: U256::from(expand_to_18_decimals(1)),
        sqrt_price_limit: Some(encode_sqrt_ratio_x96(200, 100)),
    }
}

/// Swap token0 for exactly 0.0000000000000010000 token1
fn swap_0_for_exact_1_small_amount() -> SwapTestCase {
    SwapTestCase::Swap0ForExact1 {
        amount1: U256::from(1000),
        sqrt_price_limit: None,
    }
}

/// Swap token1 for exactly 0.0000000000000010000 token0
fn swap_1_for_exact_0_small_amount() -> SwapTestCase {
    SwapTestCase::Swap1ForExact0 {
        amount0: U256::from(1000),
        sqrt_price_limit: None,
    }
}

/// Swap token0 for token1 to price 0.40000
fn swap_to_lower_price_0_4() -> SwapTestCase {
    SwapTestCase::SwapToLowerPrice {
        sqrt_price_limit: encode_sqrt_ratio_x96(2, 5),
    }
}

/// Swap token1 for token0 to price 2.5000
fn swap_to_higher_price_2_5() -> SwapTestCase {
    SwapTestCase::SwapToHigherPrice {
        sqrt_price_limit: encode_sqrt_ratio_x96(5, 2),
    }
}

fn get_execution_price_string(amount0: I256, amount1: I256) -> String {
    // Convert to Decimal for precise division, mimicking JavaScript Decimal behavior
    let amount1_decimal = Decimal::from_str(&amount1.to_string()).unwrap();
    let amount0_decimal = Decimal::from_str(&amount0.to_string()).unwrap();
    let execution_price = amount1_decimal.div(amount0_decimal).mul(Decimal::from(-1));

    // Format to 5 significant digits to mimic toPrecision(5)
    format!("{execution_price:.5}")
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_string()
}

fn format_price(sqrt_price_x96: U160) -> String {
    // Convert to U256 for calculations
    let sqrt_price = U256::from(sqrt_price_x96);

    // Square the price and divide by 2^192
    // (sqrtPrice / 2^96)^2 = sqrtPrice^2 / 2^192
    let price_squared = sqrt_price * sqrt_price;
    let divisor = U256::from(1_u128) << 192;

    // Get integer and fractional parts
    let integer_part = price_squared / divisor;
    let remainder = price_squared % divisor;

    // Calculate 5 decimal places for rounding to 4
    let decimal_part =
        (remainder * U256::from(100_000_u64) + divisor / U256::from(2_u64)) / divisor;

    // Round to 4 decimal places
    let rounded_decimal = decimal_part / U256::from(10_u64);

    // Handle carry from rounding
    if rounded_decimal >= U256::from(10000_u64) {
        format!("{}.0000", integer_part + U256::from(1_u64))
    } else {
        format!("{integer_part}.{rounded_decimal:04}")
    }
}

fn test_pool_swaps(pool_test_case: PoolTestCase) {
    // Initialize the profiler
    let pool_definition = pool_definition(
        Some(pool_test_case.fee_amount),
        Some(pool_test_case.tick_spacing),
        Some(pool_test_case.starting_price),
    );
    let mut initial_profiler = PoolProfiler::new(Arc::new(pool_definition));
    initial_profiler
        .initialize(pool_test_case.starting_price)
        .unwrap();

    for mint in &pool_test_case.positions {
        initial_profiler
            .execute_mint(
                lp_address(),
                create_block_position(),
                mint.tick_lower,
                mint.tick_upper,
                mint.liquidity,
            )
            .unwrap();
    }

    for (swap, expected_result) in pool_test_case.tests {
        let mut profiler = initial_profiler.clone();

        let pool_balance0 = profiler.estimate_balance_of_token0();
        let pool_balance1 = profiler.estimate_balance_of_token1();
        let tick_before = profiler.state.current_tick;
        assert_eq!(pool_balance0, expected_result.amount0_before);
        assert_eq!(pool_balance1, expected_result.amount1_before);
        assert_eq!(tick_before, expected_result.tick_before);
        assert_eq!(
            format_price(profiler.state.price_sqrt_ratio_x96),
            expected_result.pool_price_before
        );

        // Execute swap and test
        match quote_swap(&profiler, swap) {
            Ok(swap_quote) => {
                // Apply swap quote to have the correct pool profiler state
                profiler.apply_swap_quote(&swap_quote);

                assert_eq!(swap_quote.amount0, expected_result.amount0_delta);
                assert_eq!(swap_quote.amount1, expected_result.amount1_delta);
                assert_eq!(profiler.state.current_tick, expected_result.tick_after);
                assert_eq!(
                    format_price(profiler.state.price_sqrt_ratio_x96),
                    expected_result.pool_price_after
                );
                assert_eq!(
                    profiler.state.fee_growth_global_0,
                    expected_result.fee_growth_global_0
                );
                assert_eq!(
                    profiler.state.fee_growth_global_1,
                    expected_result.fee_growth_global_1
                );
                assert_eq!(
                    get_execution_price_string(
                        expected_result.amount0_delta,
                        expected_result.amount1_delta
                    ),
                    expected_result.execution_price
                );
            }
            Err(e) => {
                panic!("Add error testing for failed swap: {e}")
            }
        }
    }
}

#[rstest]
fn test_swaps_for_pool_high_fee_1on1_price_2e18_max_liquidity() {
    test_pool_swaps(pool_high_fee_1on1_price_2e18_max_liquidity());
}

#[rstest]
#[case::zero_for_one(
    true,
    encode_sqrt_ratio_x96(50, 100),
    "836795075501202120",
    "-585786437626904951"
)]
#[case::one_for_zero(
    false,
    encode_sqrt_ratio_x96(200, 100),
    "-585786437626904951",
    "836795075501202120"
)]
fn test_exact_output_stopped_by_price_limit_quotes_partial_fill_and_rejects_exact_out(
    #[case] zero_for_one: bool,
    #[case] sqrt_price_limit: U160,
    #[case] expected_amount0: &str,
    #[case] expected_amount1: &str,
) {
    // Uniswap swaps.spec "high fee, 1:1 price, 2e18 max range liquidity": exact output of 1.0000
    // stops at the price limit and fills only part of the requested amount.
    let pool_test_case = pool_high_fee_1on1_price_2e18_max_liquidity();
    let pool_definition = pool_definition(
        Some(pool_test_case.fee_amount),
        Some(pool_test_case.tick_spacing),
        Some(pool_test_case.starting_price),
    );
    let mut profiler = PoolProfiler::new(Arc::new(pool_definition));
    profiler.initialize(pool_test_case.starting_price).unwrap();
    for mint in &pool_test_case.positions {
        profiler
            .execute_mint(
                lp_address(),
                create_block_position(),
                mint.tick_lower,
                mint.tick_upper,
                mint.liquidity,
            )
            .unwrap();
    }

    let amount_out = U256::from(expand_to_18_decimals(1));

    let quote = profiler
        .quote_swap(
            -I256::from(amount_out),
            zero_for_one,
            Some(sqrt_price_limit),
        )
        .unwrap();
    let error = profiler
        .swap_exact_out(amount_out, zero_for_one, Some(sqrt_price_limit))
        .unwrap_err();

    assert_eq!(quote.amount0, I256::from_str(expected_amount0).unwrap());
    assert_eq!(quote.amount1, I256::from_str(expected_amount1).unwrap());
    assert_eq!(quote.sqrt_price_after_x96, sqrt_price_limit);
    assert_eq!(
        error.to_string(),
        "Insufficient liquidity: requested 1000000000000000000, available 585786437626904951"
    );
}

const PRICE_LIMIT_ERROR_ZERO_FOR_ONE: &str =
    "Price limit must be less than current price for zero_for_one swaps";
const PRICE_LIMIT_ERROR_ONE_FOR_ZERO: &str =
    "Price limit must be greater than current price for one_for_zero swaps";
const PRICE_LIMIT_ERROR_BELOW_MIN: &str =
    "Price limit 1 must be greater than MIN_SQRT_RATIO 4295128739";
const PRICE_LIMIT_ERROR_AT_MAX: &str = "Price limit 1461446703485210103287273052203988822378723970342 must be less than MAX_SQRT_RATIO 1461446703485210103287273052203988822378723970342";

#[rstest]
#[case::zero_for_one_limit_above_price(
    true,
    encode_sqrt_ratio_x96(5, 2),
    PRICE_LIMIT_ERROR_ZERO_FOR_ONE
)]
#[case::zero_for_one_limit_at_price(
    true,
    encode_sqrt_ratio_x96(1, 1),
    PRICE_LIMIT_ERROR_ZERO_FOR_ONE
)]
#[case::one_for_zero_limit_below_price(
    false,
    encode_sqrt_ratio_x96(2, 5),
    PRICE_LIMIT_ERROR_ONE_FOR_ZERO
)]
#[case::one_for_zero_limit_at_price(
    false,
    encode_sqrt_ratio_x96(1, 1),
    PRICE_LIMIT_ERROR_ONE_FOR_ZERO
)]
#[case::zero_for_one_limit_at_min_ratio(
    true,
    MIN_SQRT_RATIO,
    "Price limit 4295128739 must be greater than MIN_SQRT_RATIO 4295128739"
)]
#[case::zero_for_one_limit_below_min_ratio(true, U160::from(1), PRICE_LIMIT_ERROR_BELOW_MIN)]
#[case::one_for_zero_limit_at_max_ratio(false, MAX_SQRT_RATIO, PRICE_LIMIT_ERROR_AT_MAX)]
fn test_quote_swap_rejects_invalid_price_limit(
    medium_fee_pool_profiler: PoolProfiler,
    #[case] zero_for_one: bool,
    #[case] sqrt_price_limit: U160,
    #[case] expected_error: &str,
) {
    let error = medium_fee_pool_profiler
        .quote_swap(I256::MAX, zero_for_one, Some(sqrt_price_limit))
        .unwrap_err();

    assert_eq!(error.to_string(), expected_error);
}

#[rstest]
fn test_estimate_max_size_for_impact_high_tick_overflow() {
    let price = get_sqrt_ratio_at_tick(887_219);
    let pool = Arc::new(pool_definition(Some(3000), Some(60), Some(price)));
    let mut profiler = PoolProfiler::new(pool);
    profiler.initialize(price).unwrap();
    profiler
        .execute_mint(
            lp_address(),
            create_block_position(),
            887_160,
            887_220,
            7_944_137_103_949_194_917_442_067,
        )
        .unwrap();

    let estimate = estimate_max_size_for_impact(&profiler, 10_000, false);

    assert_eq!(
        estimate,
        U256::from(1_000_000_000_000_000_000_000_000_000_000_u128)
    );
}

#[rstest]
fn test_size_for_impact_bps_validation(medium_fee_pool_profiler: PoolProfiler) {
    // Test a subset of BPS values that work with 2e18 liquidity
    let bps_test_values = vec![100, 500, 1000];
    for target_bps in &bps_test_values {
        for zero_for_one in [true, false] {
            // Get size for target impact
            let result = medium_fee_pool_profiler
                .size_for_impact_bps_detailed(*target_bps, zero_for_one)
                .expect("Size estimation should succeed");

            // Simulate swap with that size
            let mut quote = medium_fee_pool_profiler
                .swap_exact_in(result.size, zero_for_one, None)
                .expect("Swap simulation should succeed");

            // Calculate trade info
            let pool = medium_fee_pool_profiler.pool.as_ref();
            quote
                .calculate_trade_info(&pool.token0, &pool.token1)
                .expect("Trade info calculation should succeed");

            // Extract and validate actual slippage
            let trade_info = quote
                .trade_info
                .as_ref()
                .expect("Trade info should be initialized");

            let actual_slippage = trade_info.get_slippage_bps().expect("Should get slippage");

            // Verify within tolerance (1 BPS)
            let diff = actual_slippage.abs_diff(*target_bps);
            assert!(
                diff <= 1,
                "Slippage should be within 1 BPS tolerance. Target: {target_bps}, Actual: {actual_slippage}, Diff: {diff}"
            );
        }
    }
}

#[rstest]
fn test_size_for_impact_bps_expands_bound_past_thin_active_range() {
    // The initial bound comes from the thin active range only, so reaching the target through
    // the deeper adjacent range requires upper bound expansion.
    let starting_price = encode_sqrt_ratio_x96(1, 1);
    let pool_definition = pool_definition(Some(3000), Some(60), Some(starting_price));
    let mut profiler = PoolProfiler::new(Arc::new(pool_definition));
    profiler.initialize(starting_price).unwrap();
    profiler
        .execute_mint(
            lp_address(),
            create_block_position(),
            -60,
            60,
            expand_to_18_decimals(1) / 1000,
        )
        .unwrap();
    profiler
        .execute_mint(
            lp_address(),
            create_block_position(),
            -6000,
            -60,
            expand_to_18_decimals(1) / 10,
        )
        .unwrap();

    let result = profiler.size_for_impact_bps_detailed(100, true).unwrap();
    let actual_slippage = slippage_for_size_bps(&profiler, result.size, true).unwrap();

    assert!(result.converged);
    assert_eq!(result.expansion_count, 3);
    assert_eq!(actual_slippage, result.actual_impact_bps);
    assert!(actual_slippage.abs_diff(100) <= 1);
}

#[rstest]
fn test_slippage_for_size_bps_propagates_zero_spot_price_error() {
    const TICK: i32 = 440_000;

    let sqrt_price = get_sqrt_ratio_at_tick(TICK);
    let mut pool_definition = pool_definition(Some(500), Some(10), Some(sqrt_price));
    std::mem::swap(&mut pool_definition.token0, &mut pool_definition.token1);
    let mut profiler = PoolProfiler::new(Arc::new(pool_definition));
    profiler.initialize(sqrt_price).unwrap();
    profiler
        .execute_mint(
            lp_address(),
            create_block_position(),
            PoolTick::get_min_tick(10),
            PoolTick::get_max_tick(10),
            expand_to_18_decimals(2),
        )
        .unwrap();

    let invert =
        profiler.pool.token0.get_token_priority() < profiler.pool.token1.get_token_priority();
    let spot_price_before = decode_sqrt_price_x96_to_price_tokens_adjusted(
        sqrt_price,
        profiler.pool.token0.decimals,
        profiler.pool.token1.decimals,
        invert,
    )
    .unwrap();
    assert!(spot_price_before.is_zero());

    let error = slippage_for_size_bps(&profiler, U256::from(1_000_000), true).unwrap_err();

    assert_eq!(
        error.to_string(),
        "Cannot calculate slippage, the spot price before is zero"
    );
}

#[rstest]
#[case::same_position(100_000, 2, 5, 1)]
#[case::earlier_block(99_999, 9, 9, 1)]
#[case::same_block_earlier_transaction(100_000, 1, 9, 1)]
#[case::same_transaction_earlier_log(100_000, 2, 4, 1)]
#[case::same_transaction_later_log(100_000, 2, 6, 2)]
#[case::same_block_later_transaction(100_000, 3, 0, 2)]
#[case::later_block(100_001, 0, 0, 2)]
fn test_process_skips_events_at_or_before_last_processed_position(
    mut profiler: PoolProfiler,
    #[case] block: u64,
    #[case] transaction_index: u32,
    #[case] log_index: u32,
    #[case] expected_mints: u64,
) {
    let tick_lower = -600;
    let tick_upper = 600;
    let liquidity: u128 = 1_000_000;
    let mut first = create_mint_event(lp_address(), tick_lower, tick_upper, liquidity);
    first.block = 100_000;
    first.transaction_index = 2;
    first.log_index = 5;
    profiler
        .process(&DexPoolData::LiquidityUpdate(first))
        .unwrap();
    let mut replayed = create_mint_event(lp_address(), tick_lower, tick_upper, liquidity);
    replayed.block = block;
    replayed.transaction_index = transaction_index;
    replayed.log_index = log_index;

    profiler
        .process(&DexPoolData::LiquidityUpdate(replayed))
        .unwrap();

    let position = profiler
        .get_position(&lp_address(), tick_lower, tick_upper)
        .unwrap();
    assert_eq!(position.liquidity, liquidity * u128::from(expected_mints));
    assert_eq!(profiler.analytics.total_mints, expected_mints);
}

#[rstest]
fn test_process_mint_overflow_leaves_state_unchanged() {
    use crate::defi::pool_analysis::error::{PoolEventKind, PoolProfilerError};

    let pool_definition = pool_definition(Some(500), Some(10), Some(encode_sqrt_ratio_x96(1, 1)));
    let expected_instrument_id = pool_definition.instrument_id;
    let expected_pool_identifier = pool_definition.pool_identifier;
    let mut profiler = PoolProfiler::new(Arc::new(pool_definition));
    profiler.initialize(encode_sqrt_ratio_x96(1, 1)).unwrap();

    // Drive active liquidity near u128::MAX so an in-range mint overflows.
    profiler.tick_map.liquidity = u128::MAX - 10;

    let tick_lower = -10;
    let tick_upper = 10;
    let mint_liquidity: u128 = 100;
    let owner = lp_address();
    let mint = create_mint_event(owner, tick_lower, tick_upper, mint_liquidity);
    let expected_block = mint.block;
    let expected_tx_index = mint.transaction_index;
    let expected_log_index = mint.log_index;

    let pre_active = profiler.tick_map.liquidity;
    let pre_tick_lower = profiler.get_tick(tick_lower).copied();
    let pre_tick_upper = profiler.get_tick(tick_upper).copied();
    let pre_total_mints = profiler.analytics.total_mints;

    let err = profiler
        .process(&DexPoolData::LiquidityUpdate(mint))
        .unwrap_err();
    let profiler_err = err
        .downcast_ref::<PoolProfilerError>()
        .expect("expected PoolProfilerError");

    match profiler_err {
        PoolProfilerError::LiquidityOverflow {
            location,
            current,
            delta,
        } => {
            assert_eq!(*current, pre_active);
            assert_eq!(*delta, mint_liquidity);
            assert_eq!(location.instrument_id, expected_instrument_id);
            assert_eq!(location.pool_identifier, expected_pool_identifier);
            assert_eq!(location.block, expected_block);
            assert_eq!(location.transaction_index, expected_tx_index);
            assert_eq!(location.log_index, expected_log_index);
            assert_eq!(location.event_kind, PoolEventKind::Mint);
        }
        other => panic!("expected LiquidityOverflow, was {other:?}"),
    }

    assert_eq!(profiler.tick_map.liquidity, pre_active);
    assert_eq!(profiler.get_tick(tick_lower).copied(), pre_tick_lower);
    assert_eq!(profiler.get_tick(tick_upper).copied(), pre_tick_upper);
    assert_eq!(profiler.analytics.total_mints, pre_total_mints);

    if let Some(pos) = profiler.get_position(&owner, tick_lower, tick_upper) {
        assert_eq!(pos.liquidity, 0);
    }
}

#[rstest]
fn test_process_burn_underflow_leaves_state_unchanged() {
    use crate::defi::pool_analysis::error::{PoolEventKind, PoolProfilerError};

    let pool_definition = pool_definition(Some(500), Some(10), Some(encode_sqrt_ratio_x96(1, 1)));
    let expected_instrument_id = pool_definition.instrument_id;
    let expected_pool_identifier = pool_definition.pool_identifier;
    let mut profiler = PoolProfiler::new(Arc::new(pool_definition));
    profiler.initialize(encode_sqrt_ratio_x96(1, 1)).unwrap();

    let tick_lower = -10;
    let tick_upper = 10;
    let position_liquidity: u128 = 1_000;
    let owner = lp_address();

    // Mint legally so the position holds enough to pass the position-vs-burn guard.
    let mint = create_mint_event(owner, tick_lower, tick_upper, position_liquidity);
    profiler
        .process(&DexPoolData::LiquidityUpdate(mint))
        .unwrap();

    // Simulate tick-map drift: active liquidity below the position's contribution.
    profiler.tick_map.liquidity = position_liquidity / 2;

    let burn = create_burn_event(owner, tick_lower, tick_upper, position_liquidity);
    let expected_block = burn.block;
    let expected_tx_index = burn.transaction_index;
    let expected_log_index = burn.log_index;

    let pre_active = profiler.tick_map.liquidity;
    let pre_tick_lower = profiler.get_tick(tick_lower).copied();
    let pre_tick_upper = profiler.get_tick(tick_upper).copied();
    let pre_position_liquidity = profiler
        .get_position(&owner, tick_lower, tick_upper)
        .map(|p| p.liquidity)
        .unwrap();
    let pre_total_burns = profiler.analytics.total_burns;

    let err = profiler
        .process(&DexPoolData::LiquidityUpdate(burn))
        .unwrap_err();
    let profiler_err = err
        .downcast_ref::<PoolProfilerError>()
        .expect("expected PoolProfilerError");

    match profiler_err {
        PoolProfilerError::LiquidityUnderflow {
            location,
            current,
            delta,
        } => {
            assert_eq!(*current, pre_active);
            assert_eq!(*delta, position_liquidity);
            assert_eq!(location.instrument_id, expected_instrument_id);
            assert_eq!(location.pool_identifier, expected_pool_identifier);
            assert_eq!(location.block, expected_block);
            assert_eq!(location.transaction_index, expected_tx_index);
            assert_eq!(location.log_index, expected_log_index);
            assert_eq!(location.event_kind, PoolEventKind::Burn);
        }
        other => panic!("expected LiquidityUnderflow, was {other:?}"),
    }

    assert_eq!(profiler.tick_map.liquidity, pre_active);
    assert_eq!(profiler.get_tick(tick_lower).copied(), pre_tick_lower);
    assert_eq!(profiler.get_tick(tick_upper).copied(), pre_tick_upper);
    assert_eq!(
        profiler
            .get_position(&owner, tick_lower, tick_upper)
            .unwrap()
            .liquidity,
        pre_position_liquidity
    );
    assert_eq!(profiler.analytics.total_burns, pre_total_burns);
}

#[rstest]
#[case::process_burn(false)]
#[case::execute_burn(true)]
fn test_burn_rejects_liquidity_above_i128_max(#[case] simulated: bool) {
    let pool_definition = pool_definition(Some(500), Some(10), Some(encode_sqrt_ratio_x96(1, 1)));
    let mut profiler = PoolProfiler::new(Arc::new(pool_definition));
    profiler.initialize(encode_sqrt_ratio_x96(1, 1)).unwrap();

    let owner = lp_address();
    let liquidity = i128::MAX as u128 + 1;

    let error = if simulated {
        profiler
            .execute_burn(owner, create_block_position(), -10, 10, liquidity)
            .unwrap_err()
    } else {
        profiler
            .process_burn(&create_burn_event(owner, -10, 10, liquidity))
            .unwrap_err()
    };

    assert_eq!(
        error.to_string(),
        "Liquidity 170141183460469231731687303715884105728 exceeds i128::MAX"
    );
    assert_eq!(profiler.analytics.total_burns, 0);
    assert!(profiler.get_position(&owner, -10, 10).is_none());
}

#[rstest]
fn test_process_burn_tick_underflow_leaves_state_unchanged() {
    use crate::defi::pool_analysis::error::{PoolEventKind, PoolProfilerError};

    let pool_definition = pool_definition(Some(500), Some(10), Some(encode_sqrt_ratio_x96(1, 1)));
    let expected_instrument_id = pool_definition.instrument_id;
    let expected_pool_identifier = pool_definition.pool_identifier;
    let mut profiler = PoolProfiler::new(Arc::new(pool_definition));
    profiler.initialize(encode_sqrt_ratio_x96(1, 1)).unwrap();

    let tick_lower = -10;
    let tick_upper = 10;
    let position_liquidity: u128 = 1_000;
    let owner = lp_address();
    let mint = create_mint_event(owner, tick_lower, tick_upper, position_liquidity);
    profiler
        .process(&DexPoolData::LiquidityUpdate(mint))
        .unwrap();

    profiler
        .tick_map
        .get_tick_or_init(tick_lower)
        .liquidity_gross = 0;

    let burn = create_burn_event(owner, tick_lower, tick_upper, position_liquidity);
    let expected_block = burn.block;
    let expected_tx_index = burn.transaction_index;
    let expected_log_index = burn.log_index;
    let pre_active = profiler.tick_map.liquidity;
    let pre_tick_lower = profiler.get_tick(tick_lower).copied();
    let pre_tick_upper = profiler.get_tick(tick_upper).copied();
    let pre_position_liquidity = profiler
        .get_position(&owner, tick_lower, tick_upper)
        .map(|position| position.liquidity)
        .unwrap();
    let pre_total_burns = profiler.analytics.total_burns;

    let error = profiler
        .process(&DexPoolData::LiquidityUpdate(burn))
        .unwrap_err();
    let profiler_error = error
        .downcast_ref::<PoolProfilerError>()
        .expect("expected PoolProfilerError");

    match profiler_error {
        PoolProfilerError::LiquidityUnderflow {
            location,
            current,
            delta,
        } => {
            assert_eq!(*current, 0);
            assert_eq!(*delta, position_liquidity);
            assert_eq!(location.instrument_id, expected_instrument_id);
            assert_eq!(location.pool_identifier, expected_pool_identifier);
            assert_eq!(location.block, expected_block);
            assert_eq!(location.transaction_index, expected_tx_index);
            assert_eq!(location.log_index, expected_log_index);
            assert_eq!(location.event_kind, PoolEventKind::Burn);
        }
        other => panic!("expected LiquidityUnderflow, was {other:?}"),
    }

    assert_eq!(profiler.tick_map.liquidity, pre_active);
    assert_eq!(profiler.get_tick(tick_lower).copied(), pre_tick_lower);
    assert_eq!(profiler.get_tick(tick_upper).copied(), pre_tick_upper);
    assert_eq!(
        profiler
            .get_position(&owner, tick_lower, tick_upper)
            .unwrap()
            .liquidity,
        pre_position_liquidity
    );
    assert_eq!(profiler.analytics.total_burns, pre_total_burns);
}

#[rstest]
fn test_wrap_liquidity_error_rewraps_math_overflow() {
    use crate::defi::pool_analysis::error::{
        LiquidityMathError, PoolEventKind, PoolEventLocation, PoolProfilerError,
    };

    let location = PoolEventLocation {
        instrument_id: pool_definition(None, None, None).instrument_id,
        pool_identifier: pool_definition(None, None, None).pool_identifier,
        block: 555,
        transaction_index: 3,
        log_index: 11,
        event_kind: PoolEventKind::Mint,
    };

    let math_err = anyhow::Error::from(LiquidityMathError::Overflow {
        current: 1,
        delta: 2,
    });

    let wrapped = PoolProfiler::wrap_liquidity_error(math_err, location.clone());
    let profiler_err = wrapped
        .downcast_ref::<PoolProfilerError>()
        .expect("expected PoolProfilerError after wrap");

    match profiler_err {
        PoolProfilerError::LiquidityOverflow {
            location: out_loc,
            current,
            delta,
        } => {
            assert_eq!(*current, 1);
            assert_eq!(*delta, 2);
            assert_eq!(out_loc.block, location.block);
            assert_eq!(out_loc.event_kind, location.event_kind);
        }
        other => panic!("expected LiquidityOverflow, was {other:?}"),
    }
}

#[rstest]
fn test_wrap_liquidity_error_passes_through_unrelated_anyhow() {
    use crate::defi::pool_analysis::error::{PoolEventKind, PoolEventLocation, PoolProfilerError};

    let location = PoolEventLocation {
        instrument_id: pool_definition(None, None, None).instrument_id,
        pool_identifier: pool_definition(None, None, None).pool_identifier,
        block: 0,
        transaction_index: 0,
        log_index: 0,
        event_kind: PoolEventKind::Swap,
    };

    let unrelated = anyhow::anyhow!("totally unrelated failure");

    let wrapped = PoolProfiler::wrap_liquidity_error(unrelated, location);

    assert!(wrapped.downcast_ref::<PoolProfilerError>().is_none());
    assert!(wrapped.to_string().contains("totally unrelated failure"));
}

// Boundary-swap replay regressions from real swaps on the Arbitrum WBTC/USD₮0 pool
// 0x5969...97203. The event records only the consumed amount, which is spent before the empty range
// to the boundary, so replay must keep walking to the recorded price. Pre-state and tick map are
// reconstructed from the pool's on-chain event history.

// Pre-state for the block 25008018 MIN-boundary swap.
fn min_boundary_profiler() -> PoolProfiler {
    let sqrt_pre = U160::from_str("1752296436575853995018143129341").unwrap();
    let pool_def = pool_definition(Some(500), Some(10), Some(sqrt_pre));
    let mut profiler = PoolProfiler::new(Arc::new(pool_def));
    profiler.initialize(sqrt_pre).unwrap();
    profiler
        .execute_mint(
            lp_address(),
            create_block_position(),
            61930,
            61950,
            102_930_446,
        )
        .unwrap();
    profiler
}

// Pre-state for the block 105298972 (logIndex 22) MAX-boundary swap.
fn max_boundary_profiler() -> PoolProfiler {
    let sqrt_pre = U160::from_str("1336959986410146511145142826940").unwrap();
    let pool_def = pool_definition(Some(500), Some(10), Some(sqrt_pre));
    let mut profiler = PoolProfiler::new(Arc::new(pool_def));
    profiler.initialize(sqrt_pre).unwrap();
    profiler
        .execute_mint(
            lp_address(),
            create_block_position(),
            56220,
            56520,
            730_321_654,
        )
        .unwrap();
    profiler
}

#[rstest]
#[case::downward(encode_sqrt_ratio_x96(1, 2))]
#[case::equal(encode_sqrt_ratio_x96(1, 1))]
#[case::upward(encode_sqrt_ratio_x96(2, 1))]
fn test_process_swap_replays_zero_amount_empty_range(#[case] sqrt_price_x96: U160) {
    let mut profiler = empty_low_fee_pool_profiler();
    profiler.state.fee_growth_global_0 = U256::from(11);
    profiler.state.fee_growth_global_1 = U256::from(22);
    let tick = get_tick_at_sqrt_ratio(sqrt_price_x96);
    let pool = Arc::clone(&profiler.pool);

    let swap = PoolSwap::new(
        arbitrum(),
        uniswap_v3(),
        pool.instrument_id,
        pool.pool_identifier,
        1,
        "0xdeadbeef".to_string(),
        2,
        3,
        UnixNanos::from(4),
        UnixNanos::from(5),
        user_address(),
        lp_address(),
        I256::ZERO,
        I256::ZERO,
        sqrt_price_x96,
        0,
        tick,
    );

    profiler.process_swap(&swap).unwrap();

    assert_eq!(profiler.state.price_sqrt_ratio_x96, sqrt_price_x96);
    assert_eq!(profiler.state.current_tick, tick);
    assert_eq!(profiler.tick_map.liquidity, 0);
    assert_eq!(profiler.state.fee_growth_global_0, U256::from(11));
    assert_eq!(profiler.state.fee_growth_global_1, U256::from(22));
}

#[rstest]
fn test_process_swap_preserves_fee_growth_for_desynced_zero_amount_event() {
    let mut profiler = empty_low_fee_pool_profiler();
    profiler
        .execute_mint(lp_address(), create_block_position(), -60, 60, 1_000)
        .unwrap();
    profiler.state.fee_growth_global_0 = U256::from(11);
    profiler.state.fee_growth_global_1 = U256::from(22);
    let sqrt_price_x96 = get_sqrt_ratio_at_tick(-30);
    let pool = Arc::clone(&profiler.pool);

    let swap = PoolSwap::new(
        arbitrum(),
        uniswap_v3(),
        pool.instrument_id,
        pool.pool_identifier,
        1,
        "0xdeadbeef".to_string(),
        2,
        3,
        UnixNanos::from(4),
        UnixNanos::from(5),
        user_address(),
        lp_address(),
        I256::ZERO,
        I256::ZERO,
        sqrt_price_x96,
        0,
        -30,
    );

    profiler.process_swap(&swap).unwrap();

    assert_eq!(profiler.state.price_sqrt_ratio_x96, sqrt_price_x96);
    assert_eq!(profiler.state.current_tick, -30);
    assert_eq!(profiler.tick_map.liquidity, 0);
    assert_eq!(profiler.state.fee_growth_global_0, U256::from(11));
    assert_eq!(profiler.state.fee_growth_global_1, U256::from(22));
}

#[rstest]
fn test_execute_swap_zero_amount_equal_price_preserves_fee_growth() {
    let mut profiler = empty_low_fee_pool_profiler();
    profiler.state.fee_growth_global_0 = U256::from(11);
    profiler.state.fee_growth_global_1 = U256::from(22);

    let swap = profiler
        .execute_swap(
            user_address(),
            lp_address(),
            create_block_position(),
            true,
            I256::ZERO,
            profiler.state.price_sqrt_ratio_x96,
        )
        .unwrap();

    assert_eq!(swap.amount0, I256::ZERO);
    assert_eq!(swap.amount1, I256::ZERO);
    assert_eq!(profiler.state.fee_growth_global_0, U256::from(11));
    assert_eq!(profiler.state.fee_growth_global_1, U256::from(22));
}

#[rstest]
#[case::below_min(true, U160::from(1), PRICE_LIMIT_ERROR_BELOW_MIN)]
#[case::at_max(false, MAX_SQRT_RATIO, PRICE_LIMIT_ERROR_AT_MAX)]
fn test_simulate_rejects_unreachable_price_limit_within_timeout(
    #[case] zero_for_one: bool,
    #[case] sqrt_price_limit_x96: U160,
    #[case] expected_error: &str,
) {
    let profiler = empty_low_fee_pool_profiler();
    let (sender, receiver) = std::sync::mpsc::channel();

    let simulation = std::thread::spawn(move || {
        let result = profiler.simulate_swap_through_ticks(
            I256::ONE,
            zero_for_one,
            sqrt_price_limit_x96,
            true,
        );
        sender.send(result).unwrap();
    });

    let result = receiver
        .recv_timeout(std::time::Duration::from_secs(1))
        .expect("Swap simulation should terminate");
    simulation.join().unwrap();
    let error = result.unwrap_err();

    assert_eq!(error.to_string(), expected_error);
}

#[rstest]
#[case::below_min(true, U160::from(1), PoolTick::MIN_TICK, PRICE_LIMIT_ERROR_BELOW_MIN)]
#[case::at_max(false, MAX_SQRT_RATIO, PoolTick::MAX_TICK, PRICE_LIMIT_ERROR_AT_MAX)]
#[case::wrong_direction_down(
    true,
    encode_sqrt_ratio_x96(2, 1),
    get_tick_at_sqrt_ratio(encode_sqrt_ratio_x96(2, 1)),
    PRICE_LIMIT_ERROR_ZERO_FOR_ONE
)]
#[case::wrong_direction_up(
    false,
    encode_sqrt_ratio_x96(1, 2),
    get_tick_at_sqrt_ratio(encode_sqrt_ratio_x96(1, 2)),
    PRICE_LIMIT_ERROR_ONE_FOR_ZERO
)]
fn test_mutating_swap_paths_reject_unreachable_price_limit_without_mutation(
    #[case] zero_for_one: bool,
    #[case] sqrt_price_x96: U160,
    #[case] tick: i32,
    #[case] expected_error: &str,
) {
    let mut profiler = empty_low_fee_pool_profiler();
    let before = profiler.clone();

    let amount0 = if zero_for_one { I256::ONE } else { -I256::ONE };
    let amount1 = -amount0;
    let pool = Arc::clone(&profiler.pool);
    let execute_error = profiler
        .execute_swap(
            user_address(),
            lp_address(),
            create_block_position(),
            zero_for_one,
            I256::ONE,
            sqrt_price_x96,
        )
        .unwrap_err();

    assert_eq!(execute_error.to_string(), expected_error);
    assert_profiler_unchanged(&profiler, &before);

    let swap = PoolSwap::new(
        arbitrum(),
        uniswap_v3(),
        pool.instrument_id,
        pool.pool_identifier,
        1,
        "0xdeadbeef".to_string(),
        2,
        3,
        UnixNanos::from(4),
        UnixNanos::from(5),
        user_address(),
        lp_address(),
        amount0,
        amount1,
        sqrt_price_x96,
        0,
        tick,
    );

    let error = profiler.process_swap(&swap).unwrap_err();

    assert_eq!(error.to_string(), expected_error);
    assert_profiler_unchanged(&profiler, &before);
}

#[rstest]
fn test_simulate_replays_min_boundary_swap_through_empty_range() {
    // block 25008018: amount0=27, amount1=-12402, sqrt_after=MIN_SQRT_RATIO+1, tick=-887272, liq=0.
    let profiler = min_boundary_profiler();
    assert_eq!(profiler.state.current_tick, 61930);
    assert_eq!(profiler.get_active_liquidity(), 102_930_446);

    let event_sqrt_price = U160::from(4_295_128_740_u64); // MIN_SQRT_RATIO + 1
    let quote = profiler
        .simulate_swap_through_ticks(I256::from_str("27").unwrap(), true, event_sqrt_price, true)
        .unwrap();

    assert_eq!(quote.sqrt_price_after_x96, event_sqrt_price);
    assert_eq!(quote.tick_after, -887_272);
    assert_eq!(quote.liquidity_after, 0);
    assert_eq!(quote.amount0, I256::from_str("27").unwrap());
    assert_eq!(quote.amount1, I256::from_str("-12402").unwrap());
}

#[rstest]
fn test_simulate_replays_max_boundary_swap_through_empty_range() {
    // block 105298972 li22: amount0=-1596, amount1=454791, sqrt_after=MAX_SQRT_RATIO-1,
    // tick=887271, liq=0.
    let profiler = max_boundary_profiler();
    assert_eq!(profiler.state.current_tick, 56519);
    assert_eq!(profiler.get_active_liquidity(), 730_321_654);

    let event_sqrt_price =
        U160::from_str("1461446703485210103287273052203988822378723970341").unwrap();
    let quote = profiler
        .simulate_swap_through_ticks(
            I256::from_str("454791").unwrap(),
            false,
            event_sqrt_price,
            true,
        )
        .unwrap();

    assert_eq!(quote.sqrt_price_after_x96, event_sqrt_price);
    assert_eq!(quote.tick_after, 887_271);
    assert_eq!(quote.liquidity_after, 0);
    assert_eq!(quote.amount0, I256::from_str("-1596").unwrap());
    assert_eq!(quote.amount1, I256::from_str("454791").unwrap());
}

#[rstest]
fn test_simulate_forward_stops_at_empty_range_boundary() {
    // Forward simulation stops where the input is spent, not at the boundary price.
    let profiler = min_boundary_profiler();
    let event_sqrt_price = U160::from(4_295_128_740_u64);
    let quote = profiler
        .simulate_swap_through_ticks(I256::from_str("27").unwrap(), true, event_sqrt_price, false)
        .unwrap();

    assert_ne!(quote.sqrt_price_after_x96, event_sqrt_price);
    assert!(quote.sqrt_price_after_x96 > event_sqrt_price);
    assert_eq!(quote.tick_after, 61_929);
    assert_eq!(quote.liquidity_after, 0);
}

#[rstest]
fn test_simulate_traverse_is_noop_when_swap_stays_liquid(low_fee_pool_profiler: PoolProfiler) {
    // When liquidity never reaches zero at exhaustion, traversal is a no-op: replay equals forward.
    let amount = I256::from_str("1000").unwrap();
    let far_limit = U160::from(4_295_128_740_u64); // MIN_SQRT_RATIO + 1, far below the stop price

    let forward = low_fee_pool_profiler
        .simulate_swap_through_ticks(amount, true, far_limit, false)
        .unwrap();
    let replay = low_fee_pool_profiler
        .simulate_swap_through_ticks(amount, true, far_limit, true)
        .unwrap();

    assert!(replay.sqrt_price_after_x96 > far_limit);
    assert_eq!(replay.sqrt_price_after_x96, forward.sqrt_price_after_x96);
    assert_eq!(replay.tick_after, forward.tick_after);
    assert_eq!(replay.liquidity_after, forward.liquidity_after);
    assert_eq!(replay.amount0, forward.amount0);
    assert_eq!(replay.amount1, forward.amount1);
}

#[rstest]
#[case::above_price(10, 20, true, false)]
#[case::below_price(-20, -10, false, true)]
#[case::spanning_price(-10, 20, true, true)]
fn test_estimate_balances_match_minted_amounts(
    mut empty_low_fee_pool_profiler: PoolProfiler,
    #[case] tick_lower: i32,
    #[case] tick_upper: i32,
    #[case] holds_token0: bool,
    #[case] holds_token1: bool,
) {
    let mint = empty_low_fee_pool_profiler
        .execute_mint(
            lp_address(),
            create_block_position(),
            tick_lower,
            tick_upper,
            expand_to_18_decimals(1),
        )
        .unwrap();

    assert_eq!(
        (mint.amount0 > U256::ZERO, mint.amount1 > U256::ZERO),
        (holds_token0, holds_token1)
    );
    assert_eq!(
        (
            empty_low_fee_pool_profiler.estimate_balance_of_token0(),
            empty_low_fee_pool_profiler.estimate_balance_of_token1(),
        ),
        (mint.amount0, mint.amount1)
    );
}

#[rstest]
fn test_estimate_balances_track_swap_amounts(mut low_fee_pool_profiler: PoolProfiler) {
    let amount_in = U256::from(expand_to_18_decimals(1)) / U256::from(10);
    let balance0_before = low_fee_pool_profiler.estimate_balance_of_token0();
    let balance1_before = low_fee_pool_profiler.estimate_balance_of_token1();

    let quote = low_fee_pool_profiler
        .swap_exact_in(amount_in, true, None)
        .unwrap();
    low_fee_pool_profiler.apply_swap_quote(&quote);

    // Fees enter the estimate through fee growth, which floors per unit of liquidity
    assert!(quote.lp_fee > U256::ZERO);
    assert!(
        low_fee_pool_profiler
            .estimate_balance_of_token0()
            .abs_diff(balance0_before + amount_in)
            <= U256::from(1)
    );
    assert_eq!(
        low_fee_pool_profiler.estimate_balance_of_token1(),
        balance1_before - quote.get_output_amount()
    );
}

#[rstest]
#[case::unchanged_price_zero_for_one("1", true)]
#[case::unchanged_price_one_for_zero("1", false)]
#[case::mid_range_zero_for_one("1000007919", true)]
#[case::mid_range_one_for_zero("1000007919", false)]
fn test_simulate_replay_charges_unconsumed_input_as_fee(
    mut low_fee_pool_profiler: PoolProfiler,
    #[case] amount: &str,
    #[case] zero_for_one: bool,
    #[values(0, 68)] fee_protocol: u8,
) {
    // Replaying a swap to its recorded final price must reproduce the forward fee state, where
    // an exact-input step that runs out before its target charges all remaining input as fee.
    // Liquidity above 2^96 keeps one wei of input from moving the price, leaving that remainder.
    // The position ending at the starting tick makes a zero-for-one swap cross it before any
    // input is charged.
    low_fee_pool_profiler
        .execute_mint(
            lp_address(),
            create_block_position(),
            PoolTick::get_min_tick(10),
            PoolTick::get_max_tick(10),
            10_u128.pow(30),
        )
        .unwrap();
    low_fee_pool_profiler
        .execute_mint(
            lp_address(),
            create_block_position(),
            -10,
            0,
            10_u128.pow(30),
        )
        .unwrap();
    low_fee_pool_profiler.state.fee_protocol = fee_protocol;
    let amount = I256::from_str(amount).unwrap();

    let far_limit = if zero_for_one {
        MIN_SQRT_RATIO + U160::from(1)
    } else {
        MAX_SQRT_RATIO - U160::from(1)
    };

    let forward = low_fee_pool_profiler
        .simulate_swap_through_ticks(amount, zero_for_one, far_limit, false)
        .unwrap();
    let replay = low_fee_pool_profiler
        .simulate_swap_through_ticks(amount, zero_for_one, forward.sqrt_price_after_x96, true)
        .unwrap();

    assert_eq!(replay.amount0, forward.amount0);
    assert_eq!(replay.amount1, forward.amount1);
    assert_eq!(replay.sqrt_price_after_x96, forward.sqrt_price_after_x96);
    assert_eq!(replay.tick_after, forward.tick_after);
    assert_eq!(replay.liquidity_after, forward.liquidity_after);
    assert_eq!(
        replay.fee_growth_global_after,
        forward.fee_growth_global_after
    );
    assert_eq!(replay.lp_fee, forward.lp_fee);
    assert_eq!(replay.protocol_fee, forward.protocol_fee);
    assert_eq!(replay.crossed_ticks.len(), forward.crossed_ticks.len());
}

#[rstest]
fn test_process_swap_replays_min_boundary_to_event_state() {
    // End-to-end replay of the block 25008018 MIN-boundary swap: process the recorded event and
    // confirm the applied state matches on-chain. The matching simulate-level test proves the
    // simulation already reaches these values, so the self-correction branches do not fire here.
    let mut profiler = min_boundary_profiler();
    let pool = Arc::clone(&profiler.pool);
    let min_plus_1 = U160::from(4_295_128_740_u64);

    let swap = PoolSwap::new(
        arbitrum(),
        uniswap_v3(),
        pool.instrument_id,
        pool.pool_identifier,
        25_008_018,
        "0x95df7f94dd10".to_string(),
        0,
        7,
        UnixNanos::default(),
        UnixNanos::default(),
        user_address(),
        user_address(),
        I256::from_str("27").unwrap(),
        I256::from_str("-12402").unwrap(),
        min_plus_1,
        0,
        -887_272,
    );

    profiler.process(&DexPoolData::Swap(swap)).unwrap();

    assert_eq!(profiler.state.current_tick, -887_272);
    assert_eq!(profiler.state.price_sqrt_ratio_x96, min_plus_1);
    assert_eq!(profiler.tick_map.liquidity, 0);
}

#[rstest]
fn test_simulate_replay_stops_when_empty_walk_re_enters_liquidity() {
    // The MIN-boundary setup plus a second position below the empty gap. Replaying the consumed
    // amount (27, which exits the upper position at tick 61930) and walking the empty range must
    // STOP when it crosses back into liquidity at the lower position's upper tick, not blow through
    // that liquidity to the price limit without any input left to spend there. This is the safe-stop
    // guard `traverse_empty_ranges && current_active_liquidity == 0`.
    let sqrt_pre = U160::from_str("1752296436575853995018143129341").unwrap();
    let pool_def = pool_definition(Some(500), Some(10), Some(sqrt_pre));
    let mut profiler = PoolProfiler::new(Arc::new(pool_def));
    profiler.initialize(sqrt_pre).unwrap();
    profiler
        .execute_mint(
            lp_address(),
            create_block_position(),
            61930,
            61950,
            102_930_446,
        )
        .unwrap();
    profiler
        .execute_mint(lp_address(), create_block_position(), 50000, 50060, 500_000)
        .unwrap();
    assert_eq!(profiler.get_active_liquidity(), 102_930_446); // lower position inactive at start

    let far_limit = U160::from(4_295_128_740_u64); // MIN_SQRT_RATIO + 1, below the lower position
    let quote = profiler
        .simulate_swap_through_ticks(I256::from_str("27").unwrap(), true, far_limit, true)
        .unwrap();

    // The walk halts at the lower position's upper tick, re-activating its liquidity.
    assert_eq!(quote.tick_after, 50_059);
    assert_eq!(quote.sqrt_price_after_x96, get_sqrt_ratio_at_tick(50_060));
    assert_eq!(quote.liquidity_after, 500_000);
    assert!(quote.sqrt_price_after_x96 > far_limit);
    // Only the upper-position exit was paid for; nothing was spent in the lower position.
    assert_eq!(quote.amount0, I256::from_str("27").unwrap());
}

#[rstest]
fn test_swap_protocol_fee_split_matches_fee_protocol(mut medium_fee_pool_profiler: PoolProfiler) {
    // A single-step swap (no tick crossing) lets us pin the protocol-fee split exactly: the total
    // fee is independent of fee_protocol, which only splits it. token0-in uses the lower nibble.
    let amount = I256::from_str("1000000000").unwrap();

    let no_protocol = medium_fee_pool_profiler
        .quote_swap(amount, true, None)
        .unwrap();
    assert_eq!(no_protocol.protocol_fee, U256::ZERO);
    let total_fee = no_protocol.lp_fee;
    assert!(total_fee > U256::ZERO);
    assert!(no_protocol.crossed_ticks.is_empty()); // single step, no crossing

    // SetFeeProtocol(4, 4): token0 denominator becomes 4.
    medium_fee_pool_profiler
        .process(&DexPoolData::FeeProtocolUpdate(create_fee_protocol_update(
            4, 4,
        )))
        .unwrap();
    let with_protocol = medium_fee_pool_profiler
        .quote_swap(amount, true, None)
        .unwrap();

    assert_eq!(with_protocol.protocol_fee, total_fee / U256::from(4_u8));
    assert_eq!(
        with_protocol.lp_fee,
        total_fee - total_fee / U256::from(4_u8)
    );
    assert_eq!(with_protocol.protocol_fee + with_protocol.lp_fee, total_fee);
}

#[rstest]
fn test_swap_protocol_fee_uses_token1_nibble_for_one_for_zero(
    mut medium_fee_pool_profiler: PoolProfiler,
) {
    // SetFeeProtocol(4, 5) packs to 0x54: token0-in swaps use 1/4 and token1-in swaps use 1/5.
    let amount = I256::from_str("1000000000").unwrap();
    let total_fee_0 = medium_fee_pool_profiler
        .quote_swap(amount, true, None)
        .unwrap()
        .lp_fee;
    let total_fee_1 = medium_fee_pool_profiler
        .quote_swap(amount, false, None)
        .unwrap()
        .lp_fee;
    medium_fee_pool_profiler
        .process(&DexPoolData::FeeProtocolUpdate(create_fee_protocol_update(
            4, 5,
        )))
        .unwrap();

    let zero_for_one = medium_fee_pool_profiler
        .quote_swap(amount, true, None)
        .unwrap();
    let one_for_zero = medium_fee_pool_profiler
        .quote_swap(amount, false, None)
        .unwrap();
    medium_fee_pool_profiler.apply_swap_quote(&one_for_zero);

    assert_eq!(medium_fee_pool_profiler.state.fee_protocol, 0x54);
    assert_eq!(zero_for_one.protocol_fee, total_fee_0 / U256::from(4_u8));
    assert_eq!(one_for_zero.protocol_fee, total_fee_1 / U256::from(5_u8));
    assert_eq!(
        one_for_zero.lp_fee,
        total_fee_1 - total_fee_1 / U256::from(5_u8)
    );
    assert_eq!(
        medium_fee_pool_profiler.state.protocol_fees_token1,
        total_fee_1 / U256::from(5_u8)
    );
    assert_eq!(
        medium_fee_pool_profiler.state.protocol_fees_token0,
        U256::ZERO
    );
}

#[rstest]
fn test_pancakeswap_swap_protocol_fee_split_uses_basis_points(
    mut medium_fee_pool_profiler: PoolProfiler,
) {
    let amount = I256::from_str("1000000000").unwrap();

    let no_protocol = medium_fee_pool_profiler
        .quote_swap(amount, true, None)
        .unwrap();
    let total_fee = no_protocol.lp_fee;
    assert!(total_fee > U256::ZERO);
    assert!(no_protocol.crossed_ticks.is_empty());

    medium_fee_pool_profiler
        .process(&DexPoolData::FeeProtocolUpdate(
            create_pancakeswap_fee_protocol_update(3_200, 4_000),
        ))
        .unwrap();
    let with_protocol = medium_fee_pool_profiler
        .quote_swap(amount, true, None)
        .unwrap();
    let expected_protocol_fee = total_fee * U256::from(3_200_u32) / U256::from(10_000_u32);

    assert_eq!(with_protocol.protocol_fee, expected_protocol_fee);
    assert_eq!(with_protocol.lp_fee, total_fee - expected_protocol_fee);
    assert_eq!(with_protocol.protocol_fee + with_protocol.lp_fee, total_fee);
}

#[rstest]
fn test_fee_replay_sequence_accrues_then_collects(mut profiler: PoolProfiler) {
    // Ordered replay: mint, SetFeeProtocol, a swap that accrues protocol fees under the new split,
    // then CollectProtocol that withdraws all but the on-chain remainder.
    let min_tick = PoolTick::get_min_tick(TICK_SPACING);
    let max_tick = PoolTick::get_max_tick(TICK_SPACING);
    profiler
        .process(&DexPoolData::LiquidityUpdate(create_mint_event(
            lp_address(),
            min_tick,
            max_tick,
            1_000_000_000,
        )))
        .unwrap();
    profiler
        .process(&DexPoolData::FeeProtocolUpdate(create_fee_protocol_update(
            4, 4,
        )))
        .unwrap();
    assert_eq!(profiler.state.fee_protocol, 68);
    assert_eq!(profiler.state.protocol_fees_token0, U256::ZERO);

    // A token0-in swap accrues token0 protocol fees at the 1/4 split.
    let swap = profiler
        .execute_swap(
            user_address(),
            user_address(),
            create_block_position(),
            true,
            I256::from_str("100000000").unwrap(),
            U160::from(4_295_128_740_u64),
        )
        .unwrap();
    let accrued = profiler.state.protocol_fees_token0;
    assert!(accrued > U256::ZERO);
    assert!(swap.amount0.is_positive());

    // CollectProtocol withdraws all but one wei (Uniswap V3 leaves a remainder).
    let withdraw = u128::try_from(accrued - U256::from(1_u8)).unwrap();
    profiler
        .process(&DexPoolData::FeeProtocolCollect(
            create_fee_protocol_collect(withdraw, 0),
        ))
        .unwrap();
    assert_eq!(profiler.state.protocol_fees_token0, U256::from(1_u8));
    assert_eq!(profiler.state.protocol_fees_token1, U256::ZERO);
}

#[rstest]
fn test_profilers_replay_independently_across_threads() {
    // Four independent pools replayed on separate threads must match a sequential replay:
    // PoolProfiler holds no shared mutable state, so analyze-pools cross-pool concurrency is safe.
    // Each pool's liquidity and swap size vary by index so the outputs are genuinely distinct.
    fn replay(idx: u8) -> (i32, u128, U256) {
        let start = encode_sqrt_ratio_x96(1, 1);
        let pool_def = pool_definition(Some(500), Some(10), Some(start));
        let mut p = PoolProfiler::new(Arc::new(pool_def));
        p.initialize(start).unwrap();
        let min_tick = PoolTick::get_min_tick(10);
        let max_tick = PoolTick::get_max_tick(10);
        let liquidity = 1_000_000_000_u128 * u128::from(idx + 1);
        p.execute_mint(
            lp_address(),
            create_block_position(),
            min_tick,
            max_tick,
            liquidity,
        )
        .unwrap();
        let amount = U256::from(50_000_000_u64 * u64::from(idx + 1));
        let quote = p.swap_exact_in(amount, false, None).unwrap();
        p.apply_swap_quote(&quote);

        (
            p.state.current_tick,
            p.tick_map.liquidity,
            U256::from(p.state.price_sqrt_ratio_x96),
        )
    }

    let sequential: Vec<_> = (0_u8..4).map(replay).collect();
    // Spawn all threads before joining so they run concurrently.
    let mut handles = Vec::new();
    for i in 0_u8..4 {
        handles.push(std::thread::spawn(move || replay(i)));
    }

    let parallel: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();

    assert_eq!(sequential, parallel);
    let distinct: std::collections::HashSet<_> = sequential.iter().collect();
    assert!(distinct.len() > 1, "per-pool replays should differ");
}

#[rstest]
fn test_swap_crossing_multiple_ticks_conserves_fees() {
    // Stacked positions so one upward swap crosses several initialized ticks. The protocol/LP split
    // is per-step floor division, but it must conserve: sum of (protocol + lp) equals the total fee
    // taken with no protocol fee, regardless of how many steps the swap takes.
    let start = encode_sqrt_ratio_x96(1, 1); // tick 0
    let pool_def = pool_definition(Some(3000), Some(60), Some(start));
    let mut profiler = PoolProfiler::new(Arc::new(pool_def));
    profiler.initialize(start).unwrap();
    let min_tick = PoolTick::get_min_tick(60);
    let max_tick = PoolTick::get_max_tick(60);
    profiler
        .execute_mint(
            lp_address(),
            create_block_position(),
            min_tick,
            max_tick,
            1_000_000_000,
        )
        .unwrap();

    for (lower, upper) in [(600, 1200), (1800, 2400)] {
        profiler
            .execute_mint(
                lp_address(),
                create_block_position(),
                lower,
                upper,
                2_000_000_000,
            )
            .unwrap();
    }

    let amount = I256::from_str("5000000000000000000").unwrap();

    let no_protocol = profiler.quote_swap(amount, false, None).unwrap();
    assert_eq!(no_protocol.protocol_fee, U256::ZERO);
    assert!(
        no_protocol.crossed_ticks.len() >= 2,
        "swap should cross multiple ticks"
    );
    let total_fee = no_protocol.lp_fee;

    profiler
        .process(&DexPoolData::FeeProtocolUpdate(create_fee_protocol_update(
            4, 4,
        )))
        .unwrap();
    let with_protocol = profiler.quote_swap(amount, false, None).unwrap();

    assert_eq!(
        with_protocol.crossed_ticks.len(),
        no_protocol.crossed_ticks.len()
    );
    assert!(with_protocol.protocol_fee > U256::ZERO);
    assert_eq!(with_protocol.protocol_fee + with_protocol.lp_fee, total_fee);
}
