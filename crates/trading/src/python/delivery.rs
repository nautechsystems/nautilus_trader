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

//! Detached delivery of queued events to Python strategies and execution algorithms.
//!
//! A [`Callback`] delivers one queued event to a [`Backend`]. A data route event follows
//! [`DataDelivery`]. An order or position event runs its maintenance, which decides whether hooks
//! can run, then its specific hook when it has one, then its aggregate hook. The specific hook can
//! stop the component, so the aggregate hook needs a component that is still running.
//!
//! A strategy timer that completes a market exit runs [`MarketExit`] before the timer hook:
//! `post_market_exit`, then the pending stop, which the component registry runs with its `on_stop`
//! hook. The stop applies while the strategy can still stop after `post_market_exit`.
//!
//! Synchronous delivery uses the same order and position hook names and conversions. It calls
//! each hook while its caller holds access to the component.

use std::{any::Any, fmt::Debug};

use nautilus_common::{
    actor::{CallbackPayload, DataActor, registry::DetachedCallback},
    component::stop_component,
    enums::ComponentTrigger,
    python::{
        delivery::{DataDelivery, DataEvent, DataInvocation, HookCall, HookOwner},
        logging::PyLogger,
    },
};
use nautilus_model::{
    events::{OrderEventAny, PositionEvent},
    identifiers::ActorId,
    python::events::order::order_event_to_pyobject,
};
use pyo3::{IntoPyObjectExt, prelude::*};

use crate::strategy::{MarketExitStop, log_market_exit_stop};

// The state and maintenance a Python component gives to its deliveries
pub(super) trait Backend: DataActor + HookOwner + Debug + 'static {
    fn logger(&self) -> &PyLogger;

    // Synchronous delivery calls this instance; a collected instance is an error
    fn python_instance(&self) -> PyResult<Option<Py<PyAny>>>;

    // Runs after the data route admits the hook
    fn maintain_data_event(&mut self, _event: &DataEvent) -> Maintenance {
        Maintenance::None
    }

    // Returns whether author hooks can run; `current` is false after a lifecycle change
    fn maintain_order_event(&mut self, event: &OrderEventAny, current: bool) -> bool;

    // Returns whether author hooks can run; `current` is false after a lifecycle change
    fn maintain_position_event(&mut self, event: &PositionEvent, current: bool) -> bool;
}

// Every step that runs Python holds no access to the component
#[expect(
    clippy::large_enum_variant,
    reason = "the queue slot holds the copy inline, where its storage charge counts it"
)]
pub(super) enum Callback {
    Data {
        delivery: DataDelivery,
        exit: MarketExit,
    },
    Event {
        event: Event,
        stage: Stage,
    },
}

// What the maintenance of a data route event did
pub(super) enum Maintenance {
    None,
    Done,
    // Completed a market exit, whose hooks the delivery runs; `stop` is the pending stop
    MarketExit { stop: Option<MarketExitStop> },
}

// Whether `post_market_exit` has run for a market exit that the delivery completed
pub(super) enum MarketExit {
    Idle,
    PostHook { stop: Option<MarketExitStop> },
}

impl Callback {
    pub(super) fn new<E: CallbackPayload>(payload: &E) -> Option<Self> {
        let routed: &dyn Any = payload;
        let event = if let Some(event) = routed.downcast_ref::<OrderEventAny>() {
            Event::Order(event.clone())
        } else if let Some(event) = routed.downcast_ref::<PositionEvent>() {
            Event::Position(event.clone())
        } else {
            let delivery = DataDelivery::new(payload)?;
            return Some(Self::Data {
                delivery,
                exit: MarketExit::Idle,
            });
        };

        Some(Self::Event {
            event,
            stage: Stage::Specific,
        })
    }
}

impl<B: Backend> DetachedCallback<B> for Callback {
    type Invocation = Invocation;

    fn prepare(&mut self, component: &mut B, current: bool) -> Option<Invocation> {
        let (event, stage) = match self {
            Self::Data { delivery, exit } => {
                return prepare_data(delivery, exit, component, current);
            }
            Self::Event { event, stage } => (event, stage),
        };

        if *stage == Stage::Specific {
            *stage = Stage::Aggregate;

            if !event.maintain(component, current) {
                return None;
            }

            if let Some(name) = event.specific_hook() {
                return prepare_hook(component, name);
            }
        }

        if *stage != Stage::Aggregate {
            return None;
        }

        *stage = Stage::Complete;

        if !current || !component.core().is_running() {
            return None;
        }

        prepare_hook(component, event.aggregate_hook())
    }

    fn invoke(&mut self, invocation: Invocation, is_current: impl Fn() -> bool) {
        match (self, invocation) {
            (Self::Data { delivery, .. }, Invocation::Data(invocation)) => {
                delivery.invoke(invocation, is_current);
            }
            (Self::Data { .. }, Invocation::PostMarketExit { call, logger }) => {
                call_logged(call, &logger, is_current);
            }
            (
                Self::Data { .. },
                Invocation::Stop {
                    actor_id,
                    stop,
                    run_hook,
                },
            ) => {
                let result = if run_hook {
                    log_market_exit_stop(actor_id);
                    stop_component(&actor_id.inner())
                } else {
                    Ok(())
                };

                stop.finish(actor_id, result);
            }
            (Self::Event { event, .. }, Invocation::Hook { call, logger }) => {
                let name = call.name();
                call.call(
                    is_current,
                    |py| event_to_pyobject(py, event.clone()),
                    |e| logger.log_callback_error(name, Err(e)),
                );
            }
            // `prepare` returns only the invocation of its own event
            (Self::Data { .. }, Invocation::Hook { .. })
            | (
                Self::Event { .. },
                Invocation::Data(_) | Invocation::PostMarketExit { .. } | Invocation::Stop { .. },
            ) => {}
        }
    }
}

pub(super) enum Invocation {
    Data(DataInvocation),
    Hook {
        call: HookCall,
        logger: PyLogger,
    },
    PostMarketExit {
        call: HookCall,
        logger: PyLogger,
    },
    Stop {
        actor_id: ActorId,
        stop: MarketExitStop,
        run_hook: bool,
    },
}

// Calls a hook that takes no argument, and logs a failure as a callback error
pub(super) fn call_logged(call: HookCall, logger: &PyLogger, is_current: impl Fn() -> bool) {
    let name = call.name();
    call.invoke(
        |py, instance, name| {
            if is_current() {
                let hook = instance.bind(py).getattr(name)?;
                if is_current() {
                    hook.call0()?;
                }
            }

            Ok(())
        },
        |e| logger.log_callback_error(name, Err(e)),
    );
}

// Synchronous delivery of the specific hook of `event`; a position adjustment has none
pub(super) fn call_specific_hook<B: Backend>(component: &B, event: Event) {
    if let Some(name) = event.specific_hook() {
        call_event_hook(component, name, event);
    }
}

// Synchronous delivery of the aggregate hook of `event`
pub(super) fn call_aggregate_hook<B: Backend>(component: &B, event: Event) {
    let name = event.aggregate_hook();
    call_event_hook(component, name, event);
}

// Logs a failure as a callback error, as queued delivery does
fn call_event_hook<B: Backend>(component: &B, name: &'static str, event: Event) {
    let result = component.python_instance().and_then(|instance| {
        if let Some(instance) = instance {
            Python::attach(|py| {
                let argument = event_to_pyobject(py, event)?;
                instance.call_method1(py, name, (argument,))
            })?;
        }

        Ok(())
    });

    component.logger().log_callback_error(name, result);
}

fn prepare_data<B: Backend>(
    delivery: &mut DataDelivery,
    exit: &mut MarketExit,
    component: &mut B,
    current: bool,
) -> Option<Invocation> {
    let actor_id = component.core().actor_id();

    match std::mem::replace(exit, MarketExit::Idle) {
        MarketExit::Idle => {
            let mut completed = None;

            let invocation =
                delivery.prepare(component, current, |component, event| {
                    match component.maintain_data_event(event) {
                        Maintenance::None => false,
                        Maintenance::Done => true,
                        Maintenance::MarketExit { stop } => {
                            completed = Some(stop);
                            true
                        }
                    }
                });

            let Some(stop) = completed else {
                return invocation.map(Invocation::Data);
            };

            *exit = MarketExit::PostHook { stop };

            if let Some(call) = component.hook("post_market_exit") {
                let logger = component.logger().clone();
                return Some(Invocation::PostMarketExit { call, logger });
            }

            prepare_data(delivery, exit, component, current)
        }
        MarketExit::PostHook { stop } => {
            // The stop applies while the strategy can still stop, which the hook can change
            let mut state = component.core().state();

            if let Some(stop) = stop {
                return Some(Invocation::Stop {
                    actor_id,
                    stop,
                    run_hook: state.transition(&ComponentTrigger::Stop).is_ok(),
                });
            }

            prepare_data(delivery, exit, component, current)
        }
    }
}

fn prepare_hook<B: Backend>(component: &B, name: &'static str) -> Option<Invocation> {
    let call = component.hook(name)?;
    let logger = component.logger().clone();
    Some(Invocation::Hook { call, logger })
}

#[derive(PartialEq, Eq)]
pub(super) enum Stage {
    Specific,
    Aggregate,
    Complete,
}

#[derive(Clone)]
pub(super) enum Event {
    Order(OrderEventAny),
    Position(PositionEvent),
}

impl Event {
    fn maintain<B: Backend>(&self, component: &mut B, current: bool) -> bool {
        match self {
            Self::Order(event) => component.maintain_order_event(event, current),
            Self::Position(event) => component.maintain_position_event(event, current),
        }
    }

    fn specific_hook(&self) -> Option<&'static str> {
        let name = match self {
            Self::Order(event) => match event {
                OrderEventAny::Initialized(_) => "on_order_initialized",
                OrderEventAny::Denied(_) => "on_order_denied",
                OrderEventAny::Emulated(_) => "on_order_emulated",
                OrderEventAny::Released(_) => "on_order_released",
                OrderEventAny::Submitted(_) => "on_order_submitted",
                OrderEventAny::Rejected(_) => "on_order_rejected",
                OrderEventAny::Accepted(_) => "on_order_accepted",
                OrderEventAny::Canceled(_) => "on_order_canceled",
                OrderEventAny::Expired(_) => "on_order_expired",
                OrderEventAny::Triggered(_) => "on_order_triggered",
                OrderEventAny::PendingUpdate(_) => "on_order_pending_update",
                OrderEventAny::PendingCancel(_) => "on_order_pending_cancel",
                OrderEventAny::ModifyDenied(_) => "on_order_modify_denied",
                OrderEventAny::ModifyRejected(_) => "on_order_modify_rejected",
                OrderEventAny::CancelDenied(_) => "on_order_cancel_denied",
                OrderEventAny::CancelRejected(_) => "on_order_cancel_rejected",
                OrderEventAny::Updated(_) => "on_order_updated",
                OrderEventAny::Filled(_) => "on_order_filled",
                OrderEventAny::FillVoided(_) => "on_order_fill_voided",
            },
            Self::Position(event) => match event {
                PositionEvent::PositionOpened(_) => "on_position_opened",
                PositionEvent::PositionChanged(_) => "on_position_changed",
                PositionEvent::PositionClosed(_) => "on_position_closed",
                PositionEvent::PositionAdjusted(_) => return None,
            },
        };

        Some(name)
    }

    fn aggregate_hook(&self) -> &'static str {
        match self {
            Self::Order(_) => "on_order_event",
            Self::Position(_) => "on_position_event",
        }
    }
}

fn event_to_pyobject(py: Python<'_>, event: Event) -> PyResult<Py<PyAny>> {
    match event {
        Event::Order(event) => order_event_to_pyobject(py, event),
        Event::Position(event) => match event {
            PositionEvent::PositionOpened(event) => event.into_py_any(py),
            PositionEvent::PositionChanged(event) => event.into_py_any(py),
            PositionEvent::PositionClosed(event) => event.into_py_any(py),
            PositionEvent::PositionAdjusted(event) => event.into_py_any(py),
        },
    }
}
