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

//! Concentrated liquidity pool work done per swap and per liquidity event: tick math, swap
//! simulation, and mint and burn processing.

use std::{hint::black_box, sync::Arc};

use alloy_primitives::{Address, I256, U160, U256, address};
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use nautilus_core::UnixNanos;
use nautilus_model::defi::{
    AmmType, Chain, Dex, DexType, Pool, PoolIdentifier, Token,
    data::block::BlockPosition,
    pool_analysis::profiler::PoolProfiler,
    tick_map::tick_math::{get_sqrt_ratio_at_tick, get_tick_at_sqrt_ratio},
};

const OWNER: Address = address!("0x82aF49447D8a07e3bd95BD0d56f35241523fBab1");
const TICK_SPACING: i32 = 10;
const LIQUIDITY: u128 = 1_000_000_000_000_000_000;

/// Returns a pool priced inside a range, with the token amounts deposited into it.
fn funded_profiler() -> (PoolProfiler, (U256, U256)) {
    let chain = Arc::new(Chain::from_chain_id(42161).unwrap().clone());

    let dex = Dex::new(
        (*chain).clone(),
        DexType::UniswapV3,
        "0x1F98431c8aD98523631AE4a59f267346ea31F984",
        0,
        AmmType::CLAMM,
        "PoolCreated",
        "Swap",
        "Mint",
        "Burn",
        "Collect",
    );

    let token = |address, name: &str| {
        Token::new(
            Arc::clone(&chain),
            address,
            name.to_string(),
            name.to_string(),
            18,
        )
    };

    let pool_address = address!("0xBBf3209130dF7d19356d72Eb8a193e2D9Ec5c234");

    let pool = Pool::new(
        Arc::clone(&chain),
        Arc::new(dex),
        pool_address,
        PoolIdentifier::from_address(pool_address),
        0,
        token(
            address!("0x37a645648dF29205C6261289983FB04ECD70b4B3"),
            "AAA",
        ),
        token(
            address!("0x82aF49447D8a07e3bd95BD0d56f35241523fBab1"),
            "BBB",
        ),
        Some(500),
        Some(TICK_SPACING as u32),
        UnixNanos::default(),
    );

    let mut profiler = PoolProfiler::new(Arc::new(pool));
    profiler
        .initialize(get_sqrt_ratio_at_tick(TICK_SPACING / 2))
        .unwrap();
    let mut deposits = (U256::ZERO, U256::ZERO);

    // Adjacent ranges, so a large swap crosses one initialized tick per range
    for index in 0..32 {
        for lower in [-(index + 1) * TICK_SPACING, index * TICK_SPACING] {
            let mint = profiler
                .execute_mint(
                    OWNER,
                    block(index as u32),
                    lower,
                    lower + TICK_SPACING,
                    LIQUIDITY,
                )
                .unwrap();
            deposits.0 += mint.amount0;
            deposits.1 += mint.amount1;
        }
    }

    (profiler, deposits)
}

fn block(index: u32) -> BlockPosition {
    BlockPosition::new(100_000, "0x1aa3506e".to_string(), 0, index)
}

fn bench_tick_math(c: &mut Criterion) {
    const TICK: i32 = -138_770;
    let ratio: U160 = get_sqrt_ratio_at_tick(TICK);
    assert_eq!(get_tick_at_sqrt_ratio(ratio), TICK);

    c.bench_function("pool/sqrt_ratio_at_tick", |b| {
        b.iter(|| get_sqrt_ratio_at_tick(black_box(TICK)));
    });

    c.bench_function("pool/tick_at_sqrt_ratio", |b| {
        b.iter(|| get_tick_at_sqrt_ratio(black_box(ratio)));
    });
}

fn bench_swaps(c: &mut Criterion) {
    let (profiler, _) = funded_profiler();
    let mut group = c.benchmark_group("pool/quote_swap");

    for (name, amount, crossed) in [
        ("within_range", LIQUIDITY / 100_000, 0..=0),
        ("crossing_ticks", LIQUIDITY / 250, 4..=16),
    ] {
        let amount = I256::try_from(U256::from(amount)).unwrap();
        for zero_for_one in [true, false] {
            let quote = profiler.quote_swap(amount, zero_for_one, None).unwrap();
            assert!(crossed.contains(&quote.total_crossed_ticks()));
        }

        group.bench_function(name, |b| {
            b.iter(|| profiler.quote_swap(black_box(amount), true, None).unwrap());
        });
    }

    group.finish();
}

fn bench_liquidity(c: &mut Criterion) {
    let (base, deposits) = funded_profiler();
    let (lower, upper) = (-5 * TICK_SPACING, 5 * TICK_SPACING);

    // Returning the profiler keeps its drop outside the timed section
    let mint = |(mut profiler, block): (PoolProfiler, BlockPosition)| {
        profiler
            .execute_mint(OWNER, block, lower, upper, LIQUIDITY)
            .unwrap();
        profiler
    };

    let burn = |(mut profiler, block): (PoolProfiler, BlockPosition)| {
        profiler
            .execute_burn(OWNER, block, lower, upper, LIQUIDITY)
            .unwrap();
        profiler
    };

    let minted = mint((base.clone(), block(1_000)));
    assert_eq!(
        minted.get_active_liquidity(),
        base.get_active_liquidity() + LIQUIDITY
    );
    let burned = burn((minted.clone(), block(1_001)));
    assert_eq!(burned.get_active_liquidity(), base.get_active_liquidity());

    c.bench_function("pool/execute_mint", |b| {
        b.iter_batched(|| (base.clone(), block(1_000)), mint, BatchSize::SmallInput);
    });

    c.bench_function("pool/execute_burn", |b| {
        b.iter_batched(
            || (minted.clone(), block(1_001)),
            burn,
            BatchSize::SmallInput,
        );
    });

    let balances = |profiler: &PoolProfiler| {
        (
            profiler.estimate_balance_of_token0(),
            profiler.estimate_balance_of_token1(),
        )
    };

    assert_eq!(balances(&base), deposits);
    c.bench_function("pool/estimate_balances", |b| {
        b.iter(|| balances(black_box(&base)));
    });
}

criterion_group!(benches, bench_tick_math, bench_swaps, bench_liquidity);
criterion_main!(benches);
