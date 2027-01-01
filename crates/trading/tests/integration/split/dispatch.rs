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

use nautilus_common::messages::execution::CancelOrder;

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChildOutcome {
    Rejected,
    PartiallyFilledThenCanceled,
    Filled,
}

impl ChildOutcome {
    fn filled(self) -> u32 {
        match self {
            Self::Rejected => 0,
            Self::PartiallyFilledThenCanceled => 375,
            Self::Filled => 1_000,
        }
    }

    fn events(self) -> &'static [OrderStatus] {
        match self {
            Self::Rejected => &[OrderStatus::Submitted, OrderStatus::Rejected],
            Self::PartiallyFilledThenCanceled => &[
                OrderStatus::Submitted,
                OrderStatus::Accepted,
                OrderStatus::PartiallyFilled,
                OrderStatus::Canceled,
            ],
            Self::Filled => &[
                OrderStatus::Submitted,
                OrderStatus::Accepted,
                OrderStatus::Filled,
            ],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrimaryCancel {
    BeforeRestore,
    OnRestore,
    None,
}

#[rstest]
#[case(ChildOutcome::Rejected, 3_500)]
#[case(ChildOutcome::PartiallyFilledThenCanceled, 3_125)]
fn test_split_restores_unsent_child_during_reduction(
    #[case] outcome: ChildOutcome,
    #[case] remainder: u32,
    #[values(
        PrimaryCancel::BeforeRestore,
        PrimaryCancel::OnRestore,
        PrimaryCancel::None
    )]
    cancel: PrimaryCancel,
) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let request = build_order(OrderType::Market, "3500", None).build();
    let primary_id = request.client_order_id();
    let first = ClientOrderId::from("O-PRIMARY-E1");
    msgbus::subscribe_order_events(
        get_event_order_topic(request.strategy_id()).into(),
        TypedHandler::from({
            let cache = fixture.cache.clone();
            let reducing = Cell::new(false);
            move |event: &OrderEventAny| {
                if let OrderEventAny::Updated(update) = event
                    && update.client_order_id == primary_id
                    && update.quantity == Quantity::from("1500")
                {
                    reducing.set(true);

                    for &status in outcome.events() {
                        let child = cache.borrow().try_order_owned(&first).unwrap();
                        deliver_slice_event(
                            &cache,
                            &child,
                            status,
                            VenueOrderId::from("V-FIRST"),
                            outcome.filled(),
                        );
                    }
                }

                let cancel_now = match cancel {
                    PrimaryCancel::BeforeRestore => {
                        event.client_order_id() == first
                            && matches!(
                                event,
                                OrderEventAny::Rejected(_) | OrderEventAny::Canceled(_)
                            )
                    }
                    PrimaryCancel::OnRestore => {
                        reducing.get()
                            && matches!(event, OrderEventAny::Updated(update)
                            if update.client_order_id == primary_id
                            && update.quantity == Quantity::from(remainder - 1_000))
                    }
                    PrimaryCancel::None => false,
                };

                if cancel_now {
                    let cancel = CancelOrder::new(
                        event.trader_id(),
                        None,
                        event.strategy_id(),
                        event.instrument_id(),
                        primary_id,
                        None,
                        UUID4::new(),
                        0.into(),
                        None,
                        None,
                        None,
                    );

                    msgbus::send_any(ENDPOINT.into(), &TradingCommand::CancelOrder(cancel));
                }
            }
        }),
        Some(1),
    );

    fixture.submit(&request);

    let primary = fixture.order(primary_id);
    let submissions = fixture.submissions.borrow();
    assert_eq!(submissions.len(), 1);
    assert_eq!(submissions[0].client_order_id, first);
    assert_eq!(
        fixture.order(first).filled_qty(),
        Quantity::from(outcome.filled())
    );

    let (expected_status, remainder) = match cancel {
        PrimaryCancel::BeforeRestore => (OrderStatus::Canceled, 2_500),
        PrimaryCancel::OnRestore => (OrderStatus::Canceled, remainder),
        PrimaryCancel::None => (OrderStatus::Denied, remainder),
    };

    assert_eq!(primary.status(), expected_status);
    assert_eq!(fixture.submit_params(primary_id), None);
    assert_eq!(primary.quantity(), Quantity::from(remainder));
    assert_eq!(primary.leaves_qty(), Quantity::from(remainder));
    assert_eq!(
        fixture
            .cache
            .borrow()
            .orders_for_exec_spawn(&primary_id)
            .len(),
        2
    );
}

#[rstest]
#[case(ChildOutcome::Rejected, [15, 10, 6])]
#[case(ChildOutcome::PartiallyFilledThenCanceled, [70, 35, 15])]
#[case(ChildOutcome::Filled, [35, 20, 10])]
fn test_split_child_terminal_paths(
    #[values(OrderType::Market, OrderType::Limit)] kind: OrderType,
    #[values(1_u32, 2, 3)] child_index: u32,
    #[case] outcome: ChildOutcome,
    #[case] counts: [usize; 3],
    #[values(false, true)] queued: bool,
) {
    let _queued = queued.then(QueuedCallbackScope::enter);
    let events: Vec<_> = outcome.events().iter().copied().map(Some).collect();
    let mut seen = HashSet::new();

    // Each boundary returns from a risk submission, ending with the primary
    let boundaries = vec![None; 5 - child_index as usize];
    for steps in interleavings(&events, &boundaries) {
        let mut slot = child_index;
        let mut schedule = Vec::new();

        for step in steps {
            match step {
                Some(event) => schedule.push((slot, event)),
                None => slot += 1,
            }
        }

        assert!(seen.insert(schedule.clone()));
        check_dispatch_schedule(kind, child_index, outcome, queued, schedule);
    }

    assert_eq!(seen.len(), counts[child_index as usize - 1]);
}

fn check_dispatch_schedule(
    kind: OrderType,
    child_index: u32,
    outcome: ChildOutcome,
    queued: bool,
    schedule: Vec<(u32, OrderStatus)>,
) {
    let fixture = SplitFixture::new("1", Some("1"), Some("1000"));
    let request = build_order(kind, "3500", None).build();
    let primary_id = request.client_order_id();
    let selected_id = ClientOrderId::new(format!("{primary_id}-E{child_index}"));
    let (terminal_slot, terminal) = *schedule.last().unwrap();
    let interrupted = terminal_slot < 4 && !queued && outcome != ChildOutcome::Filled;

    let deliver = {
        let cache = fixture.cache.clone();
        move |slot: u32| {
            let remaining = 3_500 - slot.min(3) * 1_000;
            assert_eq!(
                cache.borrow().order(&primary_id).unwrap().quantity(),
                Quantity::from(remaining),
                "{schedule:?} at {slot}"
            );

            for &(at, status) in &schedule {
                if slot != at {
                    continue;
                }

                let child = cache.borrow().try_order_owned(&selected_id).unwrap();
                deliver_slice_event(
                    &cache,
                    &child,
                    status,
                    VenueOrderId::from("V-TERMINAL-CHILD"),
                    outcome.filled(),
                );
                let cache = cache.borrow();
                let child = cache.order(&selected_id).unwrap();

                let filled = match status {
                    OrderStatus::PartiallyFilled | OrderStatus::Canceled | OrderStatus::Filled => {
                        outcome.filled()
                    }
                    _ => 0,
                };

                let context = format_args!("{schedule:?} at {slot}");
                assert_slice(&cache, &child, status, 1_000, filled, false, context);
                let primary = cache.order(&primary_id).unwrap();

                let restored = if interrupted && status == terminal {
                    1_000 - outcome.filled()
                } else {
                    0
                };

                assert_slice(
                    &cache,
                    &primary,
                    OrderStatus::Initialized,
                    remaining + restored,
                    0,
                    slot >= 4,
                    context,
                );
            }
        }
    };

    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::risk_engine_queue_execute(),
        TypedIntoHandler::from({
            let deliver = deliver.clone();
            let submissions = fixture.submissions.clone();
            move |command| {
                let TradingCommand::SubmitOrder(command) = command else {
                    panic!("expected SubmitOrder");
                };

                submissions.borrow_mut().push(command);
                let slot = u32::try_from(submissions.borrow().len()).unwrap();
                deliver(slot);
            }
        }),
    );

    let command = TradingCommand::SubmitOrder(fixture.cache_order(&request));
    msgbus::send_any(ENDPOINT.into(), &command);

    if !interrupted {
        deliver(5);
    }

    assert_eq!(drain_callbacks(64), Ok(false));
    msgbus::send_any(ENDPOINT.into(), &command);
    assert_eq!(drain_callbacks(64), Ok(false));

    let cache = fixture.cache.borrow();
    let submissions = fixture.submissions.borrow();
    let primary = cache.order(&primary_id).unwrap();
    let child = cache.order(&selected_id).unwrap();

    let expected_count = if interrupted { terminal_slot } else { 4 };
    let expected_primary = if interrupted {
        3_500 - (terminal_slot - 1) * 1_000 - outcome.filled()
    } else {
        500
    };

    let expected: Vec<_> = (1..=expected_count)
        .map(|index| {
            if index == 4 {
                (primary_id, Quantity::from("500"))
            } else {
                (
                    ClientOrderId::new(format!("{primary_id}-E{index}")),
                    Quantity::from("1000"),
                )
            }
        })
        .collect();

    assert_eq!(
        submissions
            .iter()
            .map(|cmd| (cmd.client_order_id, cmd.order_init.quantity))
            .collect::<Vec<_>>(),
        expected,
    );

    let status = if interrupted {
        OrderStatus::Denied
    } else {
        OrderStatus::Initialized
    };

    assert_slice(
        &cache,
        &primary,
        status,
        expected_primary,
        0,
        !interrupted,
        format_args!("after dispatch"),
    );
    assert_slice(
        &cache,
        &child,
        terminal,
        1_000,
        outcome.filled(),
        false,
        format_args!("after dispatch"),
    );
    assert_eq!(
        cache.orders_for_exec_spawn(&primary_id).len(),
        expected.len() + usize::from(interrupted),
    );
}
