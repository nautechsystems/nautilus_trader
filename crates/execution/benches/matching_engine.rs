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

//! Benchmarks for [`OrderMatchingEngine`].
//!
//! Each workload uses the standalone engine construction pattern from the
//! matching engine integration tests. Engine, cache, book, order, and command
//! setup is excluded from the timed region. Post-run assertions verify exact
//! event counts and final order states so a rejection or no-op cannot be timed
//! as successful work.

#[path = "matching_engine/spread.rs"]
mod spread;

use std::{
    cell::RefCell,
    hint::black_box,
    rc::Rc,
    time::{Duration, Instant},
};

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use nautilus_common::{
    cache::Cache,
    clock::VirtualClock,
    messages::execution::{CancelOrder, ModifyOrder},
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_execution::{
    engine::ExecutionEngine,
    matching_engine::{OrderMatchingEngine, config::OrderMatchingEngineConfig},
    models::{
        fee::{FeeModelAny, MakerTakerFeeModel},
        fill::FillModelHandle,
    },
};
use nautilus_model::{
    accounts::MarginAccount,
    data::{
        Bar, BarType, BookOrder, OrderBookDelta, QuoteTick, TradeTick,
        stubs::OrderBookDeltaTestBuilder,
    },
    enums::{
        AccountType, AggressorSide, BookAction, BookType, ContingencyType, OmsType, OrderSide,
        OrderStatus, OrderType, PositionSide,
    },
    events::{OrderEventAny, account::stubs::margin_account_state},
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, StrategyId, TradeId, TraderId,
    },
    instruments::{Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt},
    orders::{Order, OrderAny, OrderTestBuilder},
    stubs::TestDefault,
    types::{Price, Quantity},
};

const MARKET_DATA_COUNT: usize = 1_000;
const ORDER_COUNT: usize = 100;
const PASSIVE_ORDER_COUNT: usize = 1_000;
const QUEUE_ORDER_COUNTS: &[usize] = &[1, 32, 256];
const LIQUIDITY_LEVEL_COUNTS: &[usize] = &[1, 10, 100];
const ITERATION_COUNT: usize = 1_000;
const BASE_TS_NS: u64 = 1_735_689_600_000_000_000;
const ACCOUNT_ID: &str = "ACCOUNT-001";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct EventCounts {
    accepted: usize,
    filled: usize,
    rejected: usize,
    updated: usize,
    canceled: usize,
    unexpected: usize,
}

struct BenchEngine {
    engine: OrderMatchingEngine,
    cache: Rc<RefCell<Cache>>,
    events: Rc<RefCell<EventCounts>>,
}

struct OrderScenario {
    state: BenchEngine,
    orders: Vec<OrderAny>,
}

struct IterateScenario {
    state: BenchEngine,
    iterations: usize,
}

struct CommandScenario<T> {
    state: BenchEngine,
    commands: Vec<T>,
}

struct ContingentScenario {
    state: BenchEngine,
    execution: Rc<RefCell<ExecutionEngine>>,
    pending: Rc<RefCell<Vec<OrderEventAny>>>,
    order_ids: Vec<[ClientOrderId; 3]>,
}

fn bench_market_data(c: &mut Criterion) {
    let instrument_id = crypto_perpetual_ethusdt().id();
    let quotes = generate_quotes(instrument_id, MARKET_DATA_COUNT);
    let trades = generate_trades(instrument_id, MARKET_DATA_COUNT);
    let deltas = generate_deltas(instrument_id, MARKET_DATA_COUNT);
    let bars = generate_bars(instrument_id, MARKET_DATA_COUNT);
    let mut group = c.benchmark_group("matching_engine/market_data");

    group.throughput(Throughput::Elements(MARKET_DATA_COUNT as u64));
    group.bench_function(BenchmarkId::new("quote_l1", MARKET_DATA_COUNT), |b| {
        b.iter_custom(|iters| {
            run_iterations(
                iters,
                || build_engine(BookType::L1_MBP),
                |state| process_quotes(state, &quotes),
                |state| {
                    assert_eq!(
                        state.engine.get_book().update_count,
                        MARKET_DATA_COUNT as u64,
                    );
                    assert_eq!(
                        state.engine.get_book().ts_last,
                        quotes.last().unwrap().ts_event
                    );
                    assert_events(state, EventCounts::default());
                },
            )
        });
    });

    group.bench_function(BenchmarkId::new("trade_l1", MARKET_DATA_COUNT), |b| {
        b.iter_custom(|iters| {
            run_iterations(
                iters,
                || build_engine(BookType::L1_MBP),
                |state| process_trades(state, &trades),
                |state| {
                    assert_eq!(
                        state.engine.get_book().update_count,
                        MARKET_DATA_COUNT as u64,
                    );
                    assert_eq!(
                        state.engine.get_book().ts_last,
                        trades.last().unwrap().ts_event
                    );
                    assert_events(state, EventCounts::default());
                },
            )
        });
    });

    group.bench_function(BenchmarkId::new("bar_l1", MARKET_DATA_COUNT), |b| {
        b.iter_custom(|iters| {
            run_iterations(
                iters,
                || {
                    build_engine_with_config(
                        BookType::L1_MBP,
                        OrderMatchingEngineConfig {
                            bar_execution: true,
                            ..Default::default()
                        },
                    )
                },
                |state| {
                    for bar in &bars {
                        state.engine.process_bar(black_box(bar));
                    }
                },
                |state| {
                    assert_eq!(
                        state.engine.get_book().ts_last,
                        bars.last().unwrap().ts_init
                    );
                    assert_events(state, EventCounts::default());
                },
            )
        });
    });

    group.bench_function(BenchmarkId::new("delta_l2", MARKET_DATA_COUNT), |b| {
        b.iter_custom(|iters| {
            run_iterations(
                iters,
                || build_engine(BookType::L2_MBP),
                |state| {
                    process_deltas(state, &deltas);
                },
                |state| {
                    assert_eq!(
                        state.engine.get_book().update_count,
                        MARKET_DATA_COUNT as u64,
                    );
                    assert_eq!(
                        state.engine.get_book().ts_last,
                        deltas.last().unwrap().ts_event
                    );
                    assert!(state.engine.get_book().has_ask());
                    assert_events(state, EventCounts::default());
                },
            )
        });
    });

    group.finish();
}

fn bench_queue_position(c: &mut Criterion) {
    let instrument_id = crypto_perpetual_ethusdt().id();
    let rest_price = Price::from("1480.00");
    let bid = book_delta(
        instrument_id,
        BookAction::Add,
        OrderSide::Buy,
        rest_price,
        Quantity::from("100.000"),
        1,
        1,
    );
    let trades = generate_trades(instrument_id, MARKET_DATA_COUNT);
    let updates = generate_queue_updates(instrument_id, rest_price, MARKET_DATA_COUNT);
    let l3_updates = generate_l3_queue_updates(instrument_id, rest_price, MARKET_DATA_COUNT);
    let quotes = generate_quotes(instrument_id, MARKET_DATA_COUNT);
    let mut group = c.benchmark_group("matching_engine/queue_position");

    group.throughput(Throughput::Elements(MARKET_DATA_COUNT as u64));

    for &order_count in QUEUE_ORDER_COUNTS {
        let orders = generate_orders(
            instrument_id,
            OrderType::Limit,
            Some(rest_price),
            order_count,
        );

        // Trades away from the tracked price expose unrelated-order scan cost
        group.bench_function(BenchmarkId::new("trade_l2_miss", order_count), |b| {
            b.iter_custom(|iters| {
                run_iterations(
                    iters,
                    || build_queue_engine(BookType::L2_MBP, &orders, Some(&bid), None),
                    |state| process_trades(state, &trades),
                    |state| {
                        assert_events(state, EventCounts::default());
                        assert_order_status(state, OrderStatus::Accepted, order_count);
                    },
                )
            });
        });

        // Level-wide updates affect every order queued at the updated price
        group.bench_function(BenchmarkId::new("delta_l2_update", order_count), |b| {
            b.iter_custom(|iters| {
                run_iterations(
                    iters,
                    || build_queue_engine(BookType::L2_MBP, &orders, Some(&bid), None),
                    |state| {
                        for delta in &updates {
                            state
                                .engine
                                .process_order_book_delta(black_box(delta))
                                .expect("L2 queue update should be processed");
                        }
                    },
                    |state| {
                        assert_eq!(
                            state.engine.get_book().update_count,
                            (MARKET_DATA_COUNT + 1) as u64,
                        );
                        assert_events(state, EventCounts::default());
                        assert_order_status(state, OrderStatus::Accepted, order_count);
                    },
                )
            });
        });

        // Per-order L3 updates expose the tracked-order lookup cost
        group.bench_function(BenchmarkId::new("delta_l3_update", order_count), |b| {
            b.iter_custom(|iters| {
                run_iterations(
                    iters,
                    || build_queue_engine(BookType::L3_MBO, &orders, Some(&bid), None),
                    |state| {
                        for delta in &l3_updates {
                            state
                                .engine
                                .process_order_book_delta(black_box(delta))
                                .expect("L3 queue update should be processed");
                        }
                    },
                    |state| {
                        assert_eq!(
                            state.engine.get_book().update_count,
                            (MARKET_DATA_COUNT + 1) as u64,
                        );
                        assert_events(state, EventCounts::default());
                        assert_order_status(state, OrderStatus::Accepted, order_count);
                    },
                )
            });
        });

        // L1 quotes repeatedly check orders waiting for their price to reach the BBO
        group.bench_function(BenchmarkId::new("quote_l1_pending", order_count), |b| {
            b.iter_custom(|iters| {
                run_iterations(
                    iters,
                    || {
                        let quote = quote(
                            instrument_id,
                            Price::from("1490.00"),
                            Price::from("1500.00"),
                            1,
                        );
                        build_queue_engine(BookType::L1_MBP, &orders, None, Some(&quote))
                    },
                    |state| process_quotes(state, &quotes),
                    |state| {
                        assert_eq!(
                            state.engine.get_book().update_count,
                            (MARKET_DATA_COUNT + 1) as u64,
                        );
                        assert_events(state, EventCounts::default());
                        assert_order_status(state, OrderStatus::Accepted, order_count);
                    },
                )
            });
        });

        // Trades away from pending L1 prices expose deferred queue scan cost
        group.bench_function(BenchmarkId::new("trade_l1_pending", order_count), |b| {
            b.iter_custom(|iters| {
                run_iterations(
                    iters,
                    || {
                        let quote = quote(
                            instrument_id,
                            Price::from("1490.00"),
                            Price::from("1500.00"),
                            0,
                        );
                        build_queue_engine(BookType::L1_MBP, &orders, None, Some(&quote))
                    },
                    |state| process_trades(state, &trades),
                    |state| {
                        assert_eq!(
                            state.engine.get_book().update_count,
                            (MARKET_DATA_COUNT + 1) as u64,
                        );
                        assert_events(state, EventCounts::default());
                        assert_order_status(state, OrderStatus::Accepted, order_count);
                        assert_eq!(state.engine.get_open_orders().len(), order_count);
                    },
                )
            });
        });
    }

    group.finish();
}

fn bench_liquidity_consumption(c: &mut Criterion) {
    let instrument_id = crypto_perpetual_ethusdt().id();
    let market_orders = generate_orders(instrument_id, OrderType::Market, None, ORDER_COUNT);
    let mut group = c.benchmark_group("matching_engine/liquidity_consumption");

    group.throughput(Throughput::Elements(ORDER_COUNT as u64));

    for &level_count in LIQUIDITY_LEVEL_COUNTS {
        for enabled in [false, true] {
            group.bench_function(
                BenchmarkId::new(
                    if enabled {
                        "market_enabled"
                    } else {
                        "market_disabled"
                    },
                    level_count,
                ),
                |b| {
                    b.iter_custom(|iters| {
                        run_iterations(
                            iters,
                            || build_liquidity_order_scenario(&market_orders, level_count, enabled),
                            |scenario| {
                                let account_id = AccountId::from(ACCOUNT_ID);

                                for order in &mut scenario.orders {
                                    scenario
                                        .state
                                        .engine
                                        .process_order(black_box(order), account_id);
                                }
                            },
                            |scenario| {
                                assert_events(
                                    &scenario.state,
                                    EventCounts {
                                        filled: ORDER_COUNT,
                                        ..Default::default()
                                    },
                                );
                                assert_order_status(
                                    &scenario.state,
                                    OrderStatus::Filled,
                                    ORDER_COUNT,
                                );
                                assert_eq!(scenario.state.engine.get_open_orders().len(), 0);
                            },
                        )
                    });
                },
            );
        }
    }

    group.throughput(Throughput::Elements(MARKET_DATA_COUNT as u64));

    for &level_count in LIQUIDITY_LEVEL_COUNTS {
        let worst_price = price_from_cents(150_000 + level_count as i64 - 1);
        let trades = generate_sweep_trades(instrument_id, worst_price, MARKET_DATA_COUNT);
        group.bench_function(BenchmarkId::new("trade_seed", level_count), |b| {
            b.iter_custom(|iters| {
                run_iterations(
                    iters,
                    || build_liquidity_engine(level_count, MARKET_DATA_COUNT),
                    |state| process_trades(state, &trades),
                    |state| {
                        assert_eq!(state.engine.get_core().last, Some(worst_price));
                        assert_events(state, EventCounts::default());
                    },
                )
            });
        });
    }

    group.finish();
}

fn bench_submit(c: &mut Criterion) {
    let instrument_id = crypto_perpetual_ethusdt().id();
    let market_orders = generate_orders(instrument_id, OrderType::Market, None, ORDER_COUNT);
    let limit_orders = generate_orders(
        instrument_id,
        OrderType::Limit,
        Some(Price::from("1495.00")),
        ORDER_COUNT,
    );
    let quote = quote(
        instrument_id,
        Price::from("1490.00"),
        Price::from("1500.00"),
        1,
    );
    let ask = ask_delta(instrument_id, Quantity::from("100.000"), 1);
    let mut group = c.benchmark_group("matching_engine/submit");

    group.throughput(Throughput::Elements(ORDER_COUNT as u64));
    group.bench_function(BenchmarkId::new("market_l1", ORDER_COUNT), |b| {
        b.iter_custom(|iters| {
            run_iterations(
                iters,
                || {
                    let mut state = build_engine(BookType::L1_MBP);
                    state.engine.process_quote_tick(&quote);
                    let orders = market_orders.clone();
                    add_orders_to_cache(&state, &orders);
                    OrderScenario { state, orders }
                },
                |scenario| {
                    let account_id = AccountId::from(ACCOUNT_ID);

                    for order in &mut scenario.orders {
                        scenario
                            .state
                            .engine
                            .process_order(black_box(order), account_id);
                    }
                },
                |scenario| {
                    assert_events(
                        &scenario.state,
                        EventCounts {
                            filled: ORDER_COUNT,
                            ..Default::default()
                        },
                    );
                    assert_order_status(&scenario.state, OrderStatus::Filled, ORDER_COUNT);
                    assert_eq!(scenario.state.engine.get_open_orders().len(), 0);
                },
            )
        });
    });

    group.bench_function(BenchmarkId::new("limit_l2", ORDER_COUNT), |b| {
        b.iter_custom(|iters| {
            run_iterations(
                iters,
                || {
                    let mut state = build_engine(BookType::L2_MBP);
                    state
                        .engine
                        .process_order_book_delta(&ask)
                        .expect("L2 ask should be processed");
                    let orders = limit_orders.clone();
                    add_orders_to_cache(&state, &orders);
                    OrderScenario { state, orders }
                },
                |scenario| {
                    let account_id = AccountId::from(ACCOUNT_ID);

                    for order in &mut scenario.orders {
                        scenario
                            .state
                            .engine
                            .process_order(black_box(order), account_id);
                    }
                },
                |scenario| {
                    assert_events(
                        &scenario.state,
                        EventCounts {
                            accepted: ORDER_COUNT,
                            ..Default::default()
                        },
                    );
                    assert_order_status(&scenario.state, OrderStatus::Accepted, ORDER_COUNT);
                    assert_eq!(scenario.state.engine.get_open_orders().len(), ORDER_COUNT);
                },
            )
        });
    });

    group.finish();
}

fn bench_iterate(c: &mut Criterion) {
    let instrument_id = crypto_perpetual_ethusdt().id();
    let orders = generate_orders(
        instrument_id,
        OrderType::Limit,
        Some(Price::from("1495.00")),
        PASSIVE_ORDER_COUNT,
    );
    let ask = ask_delta(instrument_id, Quantity::from("100.000"), 1);
    let mut group = c.benchmark_group("matching_engine/iterate");

    group.throughput(Throughput::Elements(ITERATION_COUNT as u64));
    group.bench_function(
        BenchmarkId::new("passive_no_match_l2", PASSIVE_ORDER_COUNT),
        |b| {
            b.iter_custom(|iters| {
                run_iterations(
                    iters,
                    || {
                        let mut state = build_engine(BookType::L2_MBP);
                        state
                            .engine
                            .process_order_book_delta(&ask)
                            .expect("L2 ask should be processed");
                        let mut seeded_orders = orders.clone();
                        add_orders_to_cache(&state, &seeded_orders);
                        let account_id = AccountId::from(ACCOUNT_ID);
                        for order in &mut seeded_orders {
                            state.engine.process_order(order, account_id);
                        }
                        clear_events(&state);
                        IterateScenario {
                            state,
                            iterations: 0,
                        }
                    },
                    |scenario| {
                        for i in 0..ITERATION_COUNT {
                            scenario.state.engine.iterate(
                                UnixNanos::from(BASE_TS_NS + i as u64),
                                AggressorSide::NoAggressor,
                            );
                            scenario.iterations += 1;
                        }
                        black_box(scenario.iterations);
                    },
                    |scenario| {
                        assert_eq!(scenario.iterations, ITERATION_COUNT);
                        assert_events(&scenario.state, EventCounts::default());
                        assert_order_status(
                            &scenario.state,
                            OrderStatus::Accepted,
                            PASSIVE_ORDER_COUNT,
                        );
                        assert_eq!(
                            scenario.state.engine.get_open_orders().len(),
                            PASSIVE_ORDER_COUNT,
                        );
                    },
                )
            });
        },
    );

    group.finish();
}

fn bench_resting_fill(c: &mut Criterion) {
    let instrument_id = crypto_perpetual_ethusdt().id();
    let orders = generate_orders(
        instrument_id,
        OrderType::Limit,
        Some(Price::from("1495.00")),
        ORDER_COUNT,
    );
    let initial_quote = quote(
        instrument_id,
        Price::from("1490.00"),
        Price::from("1500.00"),
        1,
    );
    let crossing_quote = quote(
        instrument_id,
        Price::from("1494.00"),
        Price::from("1495.00"),
        2,
    );
    let mut group = c.benchmark_group("matching_engine/resting_fill");

    group.throughput(Throughput::Elements(ORDER_COUNT as u64));
    group.bench_function(BenchmarkId::new("quote_l1", ORDER_COUNT), |b| {
        b.iter_custom(|iters| {
            run_iterations(
                iters,
                || {
                    let mut state = build_engine(BookType::L1_MBP);
                    state.engine.process_quote_tick(&initial_quote);
                    let mut seeded_orders = orders.clone();
                    add_orders_to_cache(&state, &seeded_orders);
                    let account_id = AccountId::from(ACCOUNT_ID);
                    for order in &mut seeded_orders {
                        state.engine.process_order(order, account_id);
                    }
                    clear_events(&state);
                    state
                },
                |state| state.engine.process_quote_tick(black_box(&crossing_quote)),
                |state| {
                    assert_events(
                        state,
                        EventCounts {
                            filled: ORDER_COUNT,
                            ..Default::default()
                        },
                    );
                    assert_order_status(state, OrderStatus::Filled, ORDER_COUNT);
                    assert_eq!(state.engine.get_open_orders().len(), 0);
                },
            )
        });
    });

    group.finish();
}

fn bench_reduce_only_contingencies(c: &mut Criterion) {
    let instrument_id = crypto_perpetual_ethusdt().id();
    let mut group = c.benchmark_group("matching_engine/reduce_only_contingencies");

    for (name, oms_type, deferred, side, size, filled, updated, canceled) in [
        (
            "parent_refill_netting",
            OmsType::Netting,
            false,
            OrderSide::Sell,
            "1.000",
            2,
            4,
            0,
        ),
        (
            "parent_refill_hedging_deferred",
            OmsType::Hedging,
            true,
            OrderSide::Sell,
            "1.000",
            2,
            4,
            0,
        ),
        (
            "partial_exit_hedging",
            OmsType::Hedging,
            false,
            OrderSide::Buy,
            "1.000",
            1,
            1,
            0,
        ),
        (
            "full_exit_hedging",
            OmsType::Hedging,
            false,
            OrderSide::Buy,
            "2.000",
            1,
            0,
            2,
        ),
    ] {
        for bracket_count in [1, 16] {
            let price = Price::from(if side == OrderSide::Sell {
                "1500.00"
            } else {
                "3000.00"
            });

            let deltas: Vec<_> = (0..filled)
                .flat_map(|index| {
                    [BookAction::Add, BookAction::Delete].map(|action| {
                        book_delta(
                            instrument_id,
                            action,
                            side,
                            price,
                            Quantity::from(size),
                            3,
                            index + 3,
                        )
                    })
                })
                .collect();

            group.throughput(Throughput::Elements(
                (filled as usize * bracket_count) as u64,
            ));

            // Later fills exercise linked resizing; deferred fills retain both capacity updates
            group.bench_function(BenchmarkId::new(name, bracket_count), |b| {
                b.iter_custom(|iters| {
                    run_iterations(
                        iters,
                        || build_contingent_scenario(oms_type, deferred, bracket_count),
                        |scenario| process_deltas(&mut scenario.state, &deltas),
                        |scenario| {
                            for event in scenario.pending.borrow_mut().drain(..) {
                                scenario.execution.borrow_mut().process(&event);
                            }

                            assert_events(
                                &scenario.state,
                                EventCounts {
                                    filled: filled as usize * bracket_count,
                                    updated: updated * bracket_count,
                                    canceled: canceled * bracket_count,
                                    ..Default::default()
                                },
                            );

                            assert_contingent_positions(
                                scenario,
                                oms_type,
                                side,
                                Quantity::from(size),
                            );
                        },
                    )
                });
            });
        }
    }

    group.finish();
}

fn bench_commands(c: &mut Criterion) {
    let instrument_id = crypto_perpetual_ethusdt().id();
    let orders = generate_orders(
        instrument_id,
        OrderType::Limit,
        Some(Price::from("1495.00")),
        ORDER_COUNT,
    );
    let ask = ask_delta(instrument_id, Quantity::from("100.000"), 1);
    let modifies = modify_commands(instrument_id, &orders);
    let cancels = cancel_commands(instrument_id, &orders);
    let mut group = c.benchmark_group("matching_engine/commands");

    group.throughput(Throughput::Elements(ORDER_COUNT as u64));
    group.bench_function(BenchmarkId::new("modify_l2", ORDER_COUNT), |b| {
        b.iter_custom(|iters| {
            run_iterations(
                iters,
                || CommandScenario {
                    state: build_passive_engine(&orders, &ask),
                    commands: modifies.clone(),
                },
                |scenario| {
                    let account_id = AccountId::from(ACCOUNT_ID);

                    for command in &scenario.commands {
                        scenario
                            .state
                            .engine
                            .process_modify(black_box(command), account_id);
                    }
                },
                |scenario| {
                    assert_events(
                        &scenario.state,
                        EventCounts {
                            updated: ORDER_COUNT,
                            ..Default::default()
                        },
                    );
                    assert_order_status(&scenario.state, OrderStatus::Accepted, ORDER_COUNT);
                    assert_order_price(&scenario.state, Price::from("1494.00"), ORDER_COUNT);
                    assert_eq!(scenario.state.engine.get_open_orders().len(), ORDER_COUNT);
                },
            )
        });
    });

    group.bench_function(BenchmarkId::new("cancel_l2", ORDER_COUNT), |b| {
        b.iter_custom(|iters| {
            run_iterations(
                iters,
                || CommandScenario {
                    state: build_passive_engine(&orders, &ask),
                    commands: cancels.clone(),
                },
                |scenario| {
                    let account_id = AccountId::from(ACCOUNT_ID);

                    for command in &scenario.commands {
                        scenario
                            .state
                            .engine
                            .process_cancel(black_box(command), account_id);
                    }
                },
                |scenario| {
                    assert_events(
                        &scenario.state,
                        EventCounts {
                            canceled: ORDER_COUNT,
                            ..Default::default()
                        },
                    );
                    assert_order_status(&scenario.state, OrderStatus::Canceled, ORDER_COUNT);
                    assert_eq!(scenario.state.engine.get_open_orders().len(), 0);
                },
            )
        });
    });

    group.finish();
}

fn run_iterations<S, Setup, Workload, Verify>(
    iters: u64,
    mut setup: Setup,
    mut workload: Workload,
    mut verify: Verify,
) -> Duration
where
    Setup: FnMut() -> S,
    Workload: FnMut(&mut S),
    Verify: FnMut(&S),
{
    let mut elapsed = Duration::ZERO;

    for _ in 0..iters {
        let mut state = setup();
        let started = Instant::now();
        workload(&mut state);
        elapsed += started.elapsed();
        verify(&state);
    }

    elapsed
}

fn process_deltas(state: &mut BenchEngine, deltas: &[OrderBookDelta]) {
    for delta in deltas {
        state
            .engine
            .process_order_book_delta(black_box(delta))
            .expect("L2 delta should be processed");
    }
}

fn process_quotes(state: &mut BenchEngine, quotes: &[QuoteTick]) {
    for quote in quotes {
        state.engine.process_quote_tick(black_box(quote));
    }
}

fn process_trades(state: &mut BenchEngine, trades: &[TradeTick]) {
    for trade in trades {
        state.engine.process_trade_tick(black_box(trade));
    }
}

fn build_engine(book_type: BookType) -> BenchEngine {
    build_engine_with_config(book_type, OrderMatchingEngineConfig::default())
}

fn build_engine_with_config(book_type: BookType, config: OrderMatchingEngineConfig) -> BenchEngine {
    build_engine_with_oms(book_type, OmsType::Netting, config)
}

fn build_engine_with_oms(
    book_type: BookType,
    oms_type: OmsType,
    config: OrderMatchingEngineConfig,
) -> BenchEngine {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let cache = Rc::new(RefCell::new(Cache::default()));
    let events = Rc::new(RefCell::new(EventCounts::default()));
    let event_cache = cache.clone();
    let event_counts = events.clone();
    let mut engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        book_type,
        oms_type,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        config,
    );
    engine.set_event_handler(Rc::new(move |event| {
        event_cache
            .borrow_mut()
            .update_order(&event)
            .expect("benchmark order event should update the cache");
        record_event(&event_counts, &event);
    }));

    BenchEngine {
        engine,
        cache,
        events,
    }
}

fn build_contingent_scenario(
    oms_type: OmsType,
    deferred: bool,
    bracket_count: usize,
) -> ContingentScenario {
    let mut state = build_engine_with_oms(
        BookType::L2_MBP,
        oms_type,
        OrderMatchingEngineConfig {
            support_contingent_orders: true,
            use_reduce_only: true,
            ..Default::default()
        },
    );

    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    let account_id = AccountId::from(ACCOUNT_ID);
    let mut account_state = margin_account_state();
    account_state.account_id = account_id;
    state.cache.borrow_mut().add_instrument(instrument).unwrap();
    state
        .cache
        .borrow_mut()
        .add_account(MarginAccount::new(account_state, false).into())
        .unwrap();

    let mut execution = ExecutionEngine::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        state.cache.clone(),
        None,
    );
    execution.register_oms_type(StrategyId::test_default(), oms_type);
    let execution = Rc::new(RefCell::new(execution));
    let event_execution = execution.clone();
    let event_counts = state.events.clone();
    state.engine.set_event_handler(Rc::new(move |event| {
        record_event(&event_counts, &event);
        event_execution.borrow_mut().process(&event);
    }));

    for (side, price, order_id) in [
        (OrderSide::Buy, "1490.00", 1),
        (OrderSide::Sell, "1500.00", 2),
    ] {
        state
            .engine
            .process_order_book_delta(&book_delta(
                instrument_id,
                BookAction::Add,
                side,
                Price::from(price),
                Quantity::from("2.000"),
                order_id,
                1,
            ))
            .unwrap();
    }

    let mut order_ids = Vec::with_capacity(bracket_count);
    for index in 0..bracket_count {
        let ids =
            ["ENTRY", "SL", "TP"].map(|leg| ClientOrderId::from(format!("BENCH-{index}-{leg}")));
        let mut orders = [
            OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(instrument_id)
                .client_order_id(ids[0])
                .side(OrderSide::Buy)
                .price(Price::from("1500.00"))
                .quantity(Quantity::from("10.000"))
                .contingency_type(ContingencyType::Oto)
                .linked_order_ids(vec![ids[1], ids[2]])
                .submit(true)
                .build(),
            OrderTestBuilder::new(OrderType::StopMarket)
                .instrument_id(instrument_id)
                .client_order_id(ids[1])
                .side(OrderSide::Sell)
                .trigger_price(Price::from("1000.00"))
                .quantity(Quantity::from("2.000"))
                .reduce_only(true)
                .contingency_type(ContingencyType::Ouo)
                .parent_order_id(ids[0])
                .linked_order_ids(vec![ids[2]])
                .submit(true)
                .build(),
            OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(instrument_id)
                .client_order_id(ids[2])
                .side(OrderSide::Sell)
                .price(Price::from("3000.00"))
                .quantity(Quantity::from("2.000"))
                .reduce_only(true)
                .contingency_type(ContingencyType::Ouo)
                .parent_order_id(ids[0])
                .linked_order_ids(vec![ids[1]])
                .submit(true)
                .build(),
        ];

        // Pre-sized exits isolate later-fill costs from first-fill sizing
        add_orders_to_cache(&state, &orders);
        for order in &mut orders {
            state.engine.process_order(order, account_id);
        }

        order_ids.push(ids);
    }

    state
        .engine
        .process_order_book_delta(&book_delta(
            instrument_id,
            BookAction::Delete,
            OrderSide::Sell,
            Price::from("1500.00"),
            Quantity::from("2.000"),
            2,
            2,
        ))
        .unwrap();
    clear_events(&state);
    let pending = Rc::new(RefCell::new(Vec::new()));
    if deferred {
        let event_pending = pending.clone();
        let event_counts = state.events.clone();
        state.engine.set_event_handler(Rc::new(move |event| {
            record_event(&event_counts, &event);
            event_pending.borrow_mut().push(event);
        }));
    }

    ContingentScenario {
        state,
        execution,
        pending,
        order_ids,
    }
}

fn assert_contingent_positions(
    scenario: &ContingentScenario,
    oms_type: OmsType,
    side: OrderSide,
    size: Quantity,
) {
    let cache = scenario.state.cache.borrow();
    let refilling = side == OrderSide::Sell;

    let expected_quantity = if refilling {
        Quantity::from("4.000")
    } else {
        Quantity::from("2.000").saturating_sub(size)
    };

    let closed = expected_quantity.is_zero();

    let position_side = if closed {
        PositionSide::Flat
    } else {
        PositionSide::Long
    };

    let position_quantity = if oms_type == OmsType::Netting {
        Quantity::from_decimal_dp(
            expected_quantity.as_decimal() * rust_decimal::Decimal::from(scenario.order_ids.len()),
            expected_quantity.precision,
        )
        .unwrap()
    } else {
        expected_quantity
    };

    let entry_status = if closed {
        OrderStatus::Canceled
    } else {
        OrderStatus::PartiallyFilled
    };

    let (entry_filled, exits) = match (refilling, closed) {
        (true, _) => (
            Quantity::from("4.000"),
            [(
                OrderStatus::Accepted,
                Quantity::from("4.000"),
                Quantity::from("0.000"),
            ); 2],
        ),
        (false, true) => (
            Quantity::from("2.000"),
            [
                (
                    OrderStatus::Canceled,
                    Quantity::from("2.000"),
                    Quantity::from("0.000"),
                ),
                (
                    OrderStatus::Filled,
                    Quantity::from("2.000"),
                    Quantity::from("2.000"),
                ),
            ],
        ),
        (false, false) => (
            Quantity::from("2.000"),
            [
                (
                    OrderStatus::Accepted,
                    Quantity::from("1.000"),
                    Quantity::from("0.000"),
                ),
                (
                    OrderStatus::PartiallyFilled,
                    Quantity::from("2.000"),
                    Quantity::from("1.000"),
                ),
            ],
        ),
    };

    assert_eq!(
        scenario.state.engine.get_open_orders().len(),
        scenario.order_ids.len() * if closed { 0 } else { 3 }
    );
    assert_eq!(
        cache.positions_total_count(None, None, None, None, None),
        if oms_type == OmsType::Netting {
            1
        } else {
            scenario.order_ids.len()
        }
    );

    for &[entry_id, sl_id, tp_id] in &scenario.order_ids {
        let entry = cache.order(&entry_id).unwrap();
        assert_eq!(entry.status(), entry_status);
        assert_eq!(entry.quantity(), Quantity::from("10.000"));
        assert_eq!(entry.filled_qty(), entry_filled);
        assert_eq!(
            entry.leaves_qty(),
            Quantity::from("10.000").saturating_sub(entry_filled)
        );
        let position_id = entry.position_id().unwrap();
        let position = cache.position(&position_id).unwrap();
        assert_eq!(position.side, position_side);
        assert_eq!(position.quantity, position_quantity);

        for (id, (status, quantity, filled)) in [sl_id, tp_id].into_iter().zip(exits) {
            let order = cache.order(&id).unwrap();
            assert_eq!(order.status(), status);
            assert_eq!(order.quantity(), quantity);
            assert_eq!(order.filled_qty(), filled);
            assert_eq!(order.leaves_qty(), quantity.saturating_sub(filled));
            assert_eq!(cache.position_id(&id), Some(&position_id));
        }
    }
}

fn build_queue_engine(
    book_type: BookType,
    orders: &[OrderAny],
    level: Option<&OrderBookDelta>,
    quote: Option<&QuoteTick>,
) -> BenchEngine {
    let config = OrderMatchingEngineConfig {
        queue_position: true,
        ..OrderMatchingEngineConfig::default()
    };

    let mut state = build_engine_with_config(book_type, config);
    if let Some(level) = level {
        state
            .engine
            .process_order_book_delta(level)
            .expect("seed level should be processed");
    }

    if let Some(quote) = quote {
        state.engine.process_quote_tick(quote);
    }

    let mut seeded_orders = orders.to_vec();
    add_orders_to_cache(&state, &seeded_orders);
    let account_id = AccountId::from(ACCOUNT_ID);
    for order in &mut seeded_orders {
        state.engine.process_order(order, account_id);
    }

    clear_events(&state);
    state
}

fn build_liquidity_order_scenario(
    orders: &[OrderAny],
    level_count: usize,
    liquidity_consumption: bool,
) -> OrderScenario {
    let state = build_liquidity_engine_with_config(level_count, ORDER_COUNT, liquidity_consumption);
    let orders = orders.to_vec();
    add_orders_to_cache(&state, &orders);
    clear_events(&state);
    OrderScenario { state, orders }
}

fn build_liquidity_engine(level_count: usize, total_size: usize) -> BenchEngine {
    build_liquidity_engine_with_config(level_count, total_size, true)
}

fn build_liquidity_engine_with_config(
    level_count: usize,
    total_size: usize,
    liquidity_consumption: bool,
) -> BenchEngine {
    let instrument_id = crypto_perpetual_ethusdt().id();
    let config = OrderMatchingEngineConfig {
        liquidity_consumption,
        ..OrderMatchingEngineConfig::default()
    };

    let mut state = build_engine_with_config(BookType::L2_MBP, config);
    let bid = book_delta(
        instrument_id,
        BookAction::Add,
        OrderSide::Buy,
        Price::from("1490.00"),
        Quantity::from("1000.000"),
        10_000,
        1,
    );
    state
        .engine
        .process_order_book_delta(&bid)
        .expect("seed bid should be processed");

    for delta in generate_liquidity_levels(instrument_id, level_count, total_size) {
        state
            .engine
            .process_order_book_delta(&delta)
            .expect("seed ask should be processed");
    }

    state
}

fn build_passive_engine(orders: &[OrderAny], ask: &OrderBookDelta) -> BenchEngine {
    let mut state = build_engine(BookType::L2_MBP);
    state
        .engine
        .process_order_book_delta(ask)
        .expect("L2 ask should be processed");
    let mut seeded_orders = orders.to_vec();
    add_orders_to_cache(&state, &seeded_orders);
    let account_id = AccountId::from(ACCOUNT_ID);
    for order in &mut seeded_orders {
        state.engine.process_order(order, account_id);
    }
    clear_events(&state);
    state
}

fn add_orders_to_cache(state: &BenchEngine, orders: &[OrderAny]) {
    let mut cache = state.cache.borrow_mut();
    for order in orders {
        cache
            .add_order(order.clone(), None, None, false)
            .expect("benchmark order should be added to the cache");
    }
}

fn record_event(events: &RefCell<EventCounts>, event: &OrderEventAny) {
    let mut counts = events.borrow_mut();
    match event {
        OrderEventAny::Accepted(_) => counts.accepted += 1,
        OrderEventAny::Filled(_) => counts.filled += 1,
        OrderEventAny::Rejected(_)
        | OrderEventAny::ModifyRejected(_)
        | OrderEventAny::CancelRejected(_) => counts.rejected += 1,
        OrderEventAny::Updated(_) => counts.updated += 1,
        OrderEventAny::Canceled(_) => counts.canceled += 1,
        _ => counts.unexpected += 1,
    }
}

fn clear_events(state: &BenchEngine) {
    *state.events.borrow_mut() = EventCounts::default();
}

fn assert_events(state: &BenchEngine, expected: EventCounts) {
    assert_eq!(*state.events.borrow(), expected);
}

fn assert_order_status(state: &BenchEngine, status: OrderStatus, expected: usize) {
    let cache = state.cache.borrow();
    let orders = cache.orders(None, None, None, None, None);
    assert_eq!(orders.len(), expected);
    assert_eq!(
        orders
            .iter()
            .filter(|order| order.status() == status)
            .count(),
        expected,
    );
}

fn assert_order_price(state: &BenchEngine, price: Price, expected: usize) {
    let cache = state.cache.borrow();
    let orders = cache.orders(None, None, None, None, None);
    assert_eq!(orders.len(), expected);
    for order in orders {
        assert_eq!(order.price(), Some(price));
    }
}

fn generate_quotes(instrument_id: InstrumentId, count: usize) -> Vec<QuoteTick> {
    (0..count)
        .map(|i| {
            let bid_cents = 149_000 + i as i64 % 100;
            quote(
                instrument_id,
                price_from_cents(bid_cents),
                price_from_cents(bid_cents + 10),
                i as u64 + 1,
            )
        })
        .collect()
}

fn generate_trades(instrument_id: InstrumentId, count: usize) -> Vec<TradeTick> {
    (0..count)
        .map(|i| {
            let ts = UnixNanos::from(BASE_TS_NS + i as u64);
            TradeTick::new(
                instrument_id,
                price_from_cents(149_005 + i as i64 % 100),
                Quantity::from("1.000"),
                if i.is_multiple_of(2) {
                    AggressorSide::Buy
                } else {
                    AggressorSide::Sell
                },
                TradeId::from(format!("T-{i}").as_str()),
                ts,
                ts,
            )
        })
        .collect()
}

fn generate_bars(instrument_id: InstrumentId, count: usize) -> Vec<Bar> {
    let bar_type = BarType::from(format!("{instrument_id}-1-MINUTE-LAST-EXTERNAL").as_str());
    (0..count)
        .map(|i| {
            let open_cents = 149_000 + i as i64 % 100;
            let ts = UnixNanos::from(BASE_TS_NS + i as u64 * 60_000_000_000);
            Bar::new(
                bar_type,
                price_from_cents(open_cents),
                price_from_cents(open_cents + 20),
                price_from_cents(open_cents - 20),
                price_from_cents(open_cents + 5),
                Quantity::from("4.000"),
                ts,
                ts,
            )
        })
        .collect()
}

fn generate_sweep_trades(
    instrument_id: InstrumentId,
    price: Price,
    count: usize,
) -> Vec<TradeTick> {
    (0..count)
        .map(|i| {
            let ts = UnixNanos::from(BASE_TS_NS + count as u64 + i as u64);
            TradeTick::new(
                instrument_id,
                price,
                Quantity::from("1.000"),
                AggressorSide::Buy,
                TradeId::from(format!("T-SWEEP-{i}").as_str()),
                ts,
                ts,
            )
        })
        .collect()
}

fn generate_queue_updates(
    instrument_id: InstrumentId,
    price: Price,
    count: usize,
) -> Vec<OrderBookDelta> {
    (0..count)
        .map(|i| {
            let ts = UnixNanos::from(BASE_TS_NS + i as u64);
            OrderBookDeltaTestBuilder::new(instrument_id)
                .book_action(BookAction::Update)
                .book_order(BookOrder::new(
                    OrderSide::Buy,
                    price,
                    Quantity::from("10.000"),
                    i as u64 + 1,
                ))
                .sequence(i as u64 + 1)
                .ts_event(ts)
                .ts_init(ts)
                .build()
        })
        .collect()
}

fn generate_l3_queue_updates(
    instrument_id: InstrumentId,
    price: Price,
    count: usize,
) -> Vec<OrderBookDelta> {
    (0..count)
        .map(|i| {
            let sequence = i as u64 + 2;
            book_delta(
                instrument_id,
                BookAction::Update,
                OrderSide::Buy,
                price,
                Quantity::from("10.000"),
                1,
                sequence,
            )
        })
        .collect()
}

fn generate_liquidity_levels(
    instrument_id: InstrumentId,
    level_count: usize,
    total_size: usize,
) -> Vec<OrderBookDelta> {
    let level_size = total_size.div_ceil(level_count);
    let size = Quantity::from(format!("{level_size}.000").as_str());

    (0..level_count)
        .map(|i| {
            let sequence = i as u64 + 2;
            book_delta(
                instrument_id,
                BookAction::Add,
                OrderSide::Sell,
                price_from_cents(150_000 + i as i64),
                size,
                sequence,
                sequence,
            )
        })
        .collect()
}

fn generate_deltas(instrument_id: InstrumentId, count: usize) -> Vec<OrderBookDelta> {
    (0..count)
        .map(|i| {
            let ts = UnixNanos::from(BASE_TS_NS + i as u64);
            OrderBookDeltaTestBuilder::new(instrument_id)
                .book_action(BookAction::Add)
                .book_order(BookOrder::new(
                    OrderSide::Sell,
                    price_from_cents(150_000 + i as i64),
                    Quantity::from("1.000"),
                    i as u64 + 1,
                ))
                .sequence(i as u64 + 1)
                .ts_event(ts)
                .ts_init(ts)
                .build()
        })
        .collect()
}

fn generate_orders(
    instrument_id: InstrumentId,
    order_type: OrderType,
    price: Option<Price>,
    count: usize,
) -> Vec<OrderAny> {
    (0..count)
        .map(|i| {
            let mut builder = OrderTestBuilder::new(order_type);
            builder
                .instrument_id(instrument_id)
                .side(OrderSide::Buy)
                .quantity(Quantity::from("1.000"))
                .client_order_id(ClientOrderId::from(format!("O-BENCH-{i:06}").as_str()))
                .submit(true);

            if let Some(price) = price {
                builder.price(price);
            }
            builder.build()
        })
        .collect()
}

fn modify_commands(instrument_id: InstrumentId, orders: &[OrderAny]) -> Vec<ModifyOrder> {
    orders
        .iter()
        .map(|order| {
            ModifyOrder::new(
                TraderId::test_default(),
                Some(ClientId::from("CLIENT-001")),
                StrategyId::test_default(),
                instrument_id,
                order.client_order_id(),
                None,
                None,
                Some(Price::from("1494.00")),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            )
        })
        .collect()
}

fn cancel_commands(instrument_id: InstrumentId, orders: &[OrderAny]) -> Vec<CancelOrder> {
    orders
        .iter()
        .map(|order| {
            CancelOrder::new(
                TraderId::test_default(),
                Some(ClientId::from("CLIENT-001")),
                StrategyId::test_default(),
                instrument_id,
                order.client_order_id(),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            )
        })
        .collect()
}

fn quote(instrument_id: InstrumentId, bid: Price, ask: Price, sequence: u64) -> QuoteTick {
    let ts = UnixNanos::from(BASE_TS_NS + sequence);
    QuoteTick::new(
        instrument_id,
        bid,
        ask,
        Quantity::from("100.000"),
        Quantity::from("100.000"),
        ts,
        ts,
    )
}

fn ask_delta(instrument_id: InstrumentId, size: Quantity, sequence: u64) -> OrderBookDelta {
    book_delta(
        instrument_id,
        BookAction::Add,
        OrderSide::Sell,
        Price::from("1500.00"),
        size,
        sequence,
        sequence,
    )
}

fn book_delta(
    instrument_id: InstrumentId,
    action: BookAction,
    side: OrderSide,
    price: Price,
    size: Quantity,
    order_id: u64,
    sequence: u64,
) -> OrderBookDelta {
    let ts = UnixNanos::from(BASE_TS_NS + sequence);
    OrderBookDeltaTestBuilder::new(instrument_id)
        .book_action(action)
        .book_order(BookOrder::new(side, price, size, order_id))
        .sequence(sequence)
        .ts_event(ts)
        .ts_init(ts)
        .build()
}

fn price_from_cents(cents: i64) -> Price {
    Price::from(format!("{}.{:02}", cents / 100, cents % 100).as_str())
}

criterion_group!(
    benches,
    bench_market_data,
    bench_queue_position,
    bench_liquidity_consumption,
    bench_submit,
    bench_iterate,
    bench_resting_fill,
    bench_reduce_only_contingencies,
    bench_commands,
    spread::bench_spreads,
);
criterion_main!(benches);
