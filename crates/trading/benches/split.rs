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

//! Measures a complete SPLIT dispatch to the risk queue, including queued callbacks.
//! A virtual clock removes pacing delays. The retry case denies the first attempt
//! and acknowledges subsequent submissions without running a venue or risk engine.

use std::{cell::RefCell, hint::black_box, rc::Rc};

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use indexmap::IndexMap;
use nautilus_common::{
    actor::{
        DataActor, QueuedCallbackScope, drain_callbacks,
        registry::{ActorEntry, deregister_actor, register_actor},
    },
    cache::Cache,
    clock::{Clock, VirtualClock},
    component::Component,
    enums::ComponentTrigger,
    messages::execution::{SubmitOrder, TradingCommand},
    msgbus::{
        self, MessageBus, MessagingSwitchboard, TypedIntoHandler,
        switchboard::get_event_order_topic,
    },
    timer::TimeEventCallback,
};
use nautilus_core::UUID4;
use nautilus_model::{
    enums::{OrderSide, OrderType},
    events::{OrderDenied, OrderEventAny, order::spec::OrderSubmittedSpec},
    identifiers::{AccountId, ClientOrderId, ExecAlgorithmId, TraderId},
    instruments::{Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt},
    orders::OrderTestBuilder,
    stubs::TestDefault,
    types::Quantity,
};
use nautilus_trading::{
    ExecutionAlgorithm, ExecutionAlgorithmConfig, ExecutionAlgorithmNative, SplitAlgorithm,
};

const PRIMARY: &str = "O-SPLIT";

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Immediate,
    Paced,
    Retry,
}

struct Dispatch {
    clock: Rc<RefCell<VirtualClock>>,
    command: Option<TradingCommand>,
    submissions: Rc<RefCell<Vec<(ClientOrderId, Quantity)>>>,
}

impl Dispatch {
    fn new(slices: u32, mode: Mode) -> Self {
        msgbus::set_message_bus(Rc::new(RefCell::new(MessageBus::default())));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock
            .borrow_mut()
            .register_default_handler(TimeEventCallback::from(|_| {}));
        let mut algo = SplitAlgorithm::new(ExecutionAlgorithmConfig::default());
        let trader_id = TraderId::test_default();
        algo.exec_algorithm_core_mut()
            .register(trader_id, clock.clone(), cache.clone())
            .unwrap();
        algo.transition_state(ComponentTrigger::Initialize).unwrap();
        algo.start().unwrap();
        register_actor(algo);

        let instrument = crypto_perpetual_ethusdt();
        let id = ClientOrderId::from(PRIMARY);
        let mut params = IndexMap::new();
        params.insert("max_child_qty".into(), "1".into());
        if mode != Mode::Immediate {
            params.insert("min_interval_secs".into(), "0.1".into());
        }

        if mode == Mode::Retry {
            params.insert("max_retries".into(), "1".into());
            params.insert("retry_delay_secs".into(), "1".into());
            params.insert("retry_max_elapsed_secs".into(), "3".into());
        }

        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .client_order_id(id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from(slices))
            .exec_algorithm_id(ExecAlgorithmId::from("SPLIT"))
            .exec_spawn_id(id)
            .exec_algorithm_params(params)
            .build();
        let command =
            SubmitOrder::from_order(&order, trader_id, None, None, UUID4::new(), 0.into());
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
            .unwrap();
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        let submissions = Rc::new(RefCell::new(Vec::with_capacity(slices as usize + 1)));
        let sent = submissions.clone();
        let timer = clock.clone();
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            TypedIntoHandler::from(move |cmd| {
                let TradingCommand::SubmitOrder(cmd) = cmd else {
                    unreachable!()
                };

                sent.borrow_mut()
                    .push((cmd.client_order_id, cmd.order_init.quantity));

                if mode == Mode::Retry {
                    let event = response(
                        &cmd,
                        sent.borrow().len() == 1,
                        timer.borrow().timestamp_ns(),
                    );
                    cache.borrow_mut().update_order(&event).unwrap();
                    msgbus::publish_order_event(get_event_order_topic(cmd.strategy_id), &event);
                }
            }),
        );

        Self {
            clock,
            command: Some(TradingCommand::SubmitOrder(command)),
            submissions,
        }
    }

    fn verify(slices: u32, mode: Mode) {
        let mut dispatch = Self::new(slices, mode);
        dispatch.run();
        let sent = dispatch.submissions.borrow();
        let attempts = slices as usize + usize::from(mode == Mode::Retry);
        assert_eq!(sent.len(), attempts);

        for (index, (id, qty)) in sent.iter().enumerate() {
            let expected = if index + 1 == attempts {
                PRIMARY.to_string()
            } else {
                format!("{PRIMARY}-E{}", index + 1)
            };

            assert_eq!(id.as_str(), expected);
            assert_eq!(*qty, Quantity::from(1_u32));
        }

        let paced = u64::from(slices - 1) * 100_000_000;

        let elapsed = match mode {
            Mode::Immediate => 0,
            Mode::Paced => paced,
            Mode::Retry => paced + 1_000_000_000,
        };

        assert_eq!(dispatch.clock.borrow().timestamp_ns().as_u64(), elapsed);
        assert_eq!(dispatch.clock.borrow().timer_count(), 0);
    }

    fn run(&mut self) {
        let _scope = QueuedCallbackScope::enter();
        let entry = ActorEntry::<SplitAlgorithm>::find(&"SPLIT".into()).unwrap();
        SplitAlgorithm::run_execute(&entry, self.command.take().unwrap()).unwrap();

        loop {
            assert!(!drain_callbacks(usize::MAX).unwrap());

            let Some(next) = self.clock.borrow().next_time_ns(PRIMARY) else {
                break;
            };

            let events = self.clock.borrow_mut().advance_time(next, true);
            for event in events {
                entry
                    .step(|algo| DataActor::on_time_event(algo, &event))
                    .unwrap()
                    .unwrap();
            }
        }
    }
}

impl Drop for Dispatch {
    fn drop(&mut self) {
        deregister_actor(&"SPLIT".into());
    }
}

fn response(cmd: &SubmitOrder, deny: bool, now: nautilus_core::UnixNanos) -> OrderEventAny {
    if deny {
        let mut denied = OrderDenied::new(
            cmd.trader_id,
            cmd.strategy_id,
            cmd.instrument_id,
            cmd.client_order_id,
            "RATE_LIMIT_EXCEEDED".into(),
            UUID4::new(),
            now,
            now,
        );

        denied.causation_id = Some(cmd.command_id);
        OrderEventAny::Denied(denied)
    } else {
        OrderEventAny::Submitted(
            OrderSubmittedSpec::builder()
                .trader_id(cmd.trader_id)
                .strategy_id(cmd.strategy_id)
                .instrument_id(cmd.instrument_id)
                .client_order_id(cmd.client_order_id)
                .account_id(AccountId::from("BINANCE-001"))
                .ts_event(now)
                .ts_init(now)
                .build(),
        )
    }
}

fn bench_split(c: &mut Criterion) {
    let mut group = c.benchmark_group("trading/split");

    for (name, mode) in [
        ("immediate", Mode::Immediate),
        ("paced", Mode::Paced),
        ("retry", Mode::Retry),
    ] {
        for slices in [1_u32, 4, 32, 256] {
            if slices == 1 && mode != Mode::Immediate {
                continue;
            }

            Dispatch::verify(slices, mode);
            group.throughput(Throughput::Elements(u64::from(slices)));
            group.bench_function(BenchmarkId::new(name, slices), |b| {
                b.iter_batched_ref(
                    || Dispatch::new(slices, mode),
                    |state| black_box(state).run(),
                    BatchSize::PerIteration,
                );
            });
        }
    }

    group.finish();
}

criterion_group!(benches, bench_split);
criterion_main!(benches);
