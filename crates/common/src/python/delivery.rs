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

//! Detached delivery of queued events to Python components.
//!
//! A queued event reaches a Python component in steps. Each step is prepared under checked access
//! to the component and runs after that access is released. A step covers indicator updates,
//! conversion, hook lookup, the hook, and the finalizers that these release.
//!
//! [`call_data_hook`] serves synchronous delivery from the same table of data route hooks. It
//! converts the borrowed payload and calls the hook while its caller holds access to the component.

use std::{any::Any, fmt::Debug, rc::Rc};

use nautilus_core::python::{to_pyruntime_err, upgrade_py_weakref};
#[cfg(feature = "defi")]
use nautilus_model::defi::{Block, Pool, PoolFeeCollect, PoolFlash, PoolLiquidityUpdate, PoolSwap};
use nautilus_model::{
    data::{
        Bar, CustomData, FundingRateUpdate, IndexPriceUpdate, InstrumentStatus, MarkPriceUpdate,
        OrderBookDeltas, OrderBookDepth, QuoteTick, TradeTick,
        close::InstrumentClose,
        option_chain::{OptionChainSlice, OptionGreeks},
    },
    instruments::InstrumentAny,
    orderbook::OrderBook,
    python::instruments::instrument_any_to_pyobject,
};
use pyo3::{IntoPyObjectExt, prelude::*, types::PyWeakrefReference};
use ustr::Ustr;

use crate::{
    actor::{
        Actor, BarReplay, CallbackPayload, DataActorNative,
        data_actor::{DataActorCore, log_error, log_not_running, log_received},
        indicators::SharedActorIndicator,
        registry::{
            DetachedCallback, actor_exists, registration_is_current, registration_snapshot,
            reserve_actor_detached,
        },
    },
    component::DetachedHook,
    messages::system::{ComponentStateChanged, QueueStateChanged, SocketStateChanged},
    python::entry::failure,
    signal::Signal,
    timer::TimeEvent,
};

/// Queues the detached callback that delivers `event` to the registered Python component
/// `actor_id`.
///
/// Reserves the queue slot before `callback` copies the event. When `callback` returns `None`,
/// the callback type cannot deliver the payload type: this logs an error and drops the event.
///
/// Returns `false` when no actor is registered under `actor_id`. `true` does not mean that the
/// event was queued.
pub fn queue<T, C, E>(actor_id: Ustr, event: &E, callback: impl FnOnce(&E) -> Option<C>) -> bool
where
    T: Actor,
    C: DetachedCallback<T>,
    E: CallbackPayload,
{
    let heap_bytes = event.heap_bytes();

    // A rejected admission is not a missing destination
    let Some(admission) = reserve_actor_detached::<T, C>(actor_id, heap_bytes) else {
        return actor_exists(&actor_id);
    };

    if let Some(callback) = callback(event) {
        admission.commit(callback);
    } else {
        let payload = std::any::type_name::<E>();
        log::error!("Python component {actor_id} has no hook for a queued {payload}");
    }

    true
}

/// A queued data route event that reaches a Python component in steps.
///
/// The steps follow the provided `handle_*` methods: log the event, update its indicators, check
/// the running state, then call the hook. The owning
/// [`DetachedCallback`](crate::actor::registry::DetachedCallback) calls [`prepare`](Self::prepare)
/// under checked access and [`invoke`](Self::invoke) after releasing it.
#[derive(Debug)]
pub struct DataDelivery {
    event: Option<DataEvent>,
    stage: DataStage,
    replay: Option<BarReplay>,
}

#[derive(Debug, PartialEq, Eq)]
enum DataStage {
    Indicators,
    Hook,
    Maintained,
    Complete,
}

impl DataDelivery {
    /// Copies `payload` for delivery, or returns `None` when its type has no data hook.
    #[must_use]
    pub fn new<E: CallbackPayload>(payload: &E) -> Option<Self> {
        let replay = (payload as &dyn Any).downcast_ref::<BarReplay>().cloned();
        let event = if replay.is_none() {
            Some(DataEvent::new(payload)?)
        } else {
            None
        };

        Some(Self {
            event,
            stage: DataStage::Indicators,
            replay,
        })
    }

    /// Prepares the next step, or returns `None` when delivery is complete.
    ///
    /// `current` is `false` when the component has changed lifecycle state since admission. The
    /// hook needs `current` and a running component; indicators update in every state.
    ///
    /// `maintain` runs under checked access after that check passes, and returns whether it ran
    /// maintenance. Maintenance can run author code, so the delivery then returns to its loop
    /// with [`DataInvocation::Recheck`], and a later call prepares the hook with a fresh
    /// `current`.
    ///
    /// Apart from `maintain`, does not attach to the Python interpreter.
    pub fn prepare<T: HookOwner>(
        &mut self,
        component: &mut T,
        current: bool,
        maintain: impl FnOnce(&mut T, &DataEvent) -> bool,
    ) -> Option<DataInvocation> {
        let mut replay_current = true;

        if self.event.is_none() {
            let (bar, current) = component
                .core()
                .bar_warmup()
                .begin_replay(self.replay.as_ref()?)?;
            self.event = Some(DataEvent::Bar(bar));
            self.stage = DataStage::Indicators;
            replay_current = current;
        }

        let invocation = self.prepare_event(component, current, replay_current, maintain);
        if invocation.is_none()
            && let Some(replay) = &self.replay
        {
            component.core().bar_warmup().finish_replay(replay);
            self.event = None;
        }
        invocation
    }

    fn prepare_event<T: HookOwner>(
        &mut self,
        component: &mut T,
        current: bool,
        replay_current: bool,
        maintain: impl FnOnce(&mut T, &DataEvent) -> bool,
    ) -> Option<DataInvocation> {
        let event = self.event.as_ref()?;

        if self.stage == DataStage::Indicators {
            self.stage = if replay_current {
                DataStage::Hook
            } else {
                DataStage::Complete
            };
            log_received(&event.payload());
            let indicators = event.indicators(component.core());
            if !indicators.is_empty() {
                return Some(DataInvocation::Indicators(indicators));
            }
        }

        let maintained = self.stage == DataStage::Maintained;
        if !maintained && self.stage != DataStage::Hook {
            return None;
        }

        self.stage = DataStage::Complete;

        if !current || !component.core().is_running() {
            log_not_running(&event.payload());
            return None;
        }

        if !maintained && maintain(component, event) {
            self.stage = DataStage::Maintained;
            return Some(DataInvocation::Recheck);
        }

        let call = component.hook(event.hook())?;
        Some(DataInvocation::Hook(call))
    }

    /// Runs `invocation` and logs its failure.
    ///
    /// An indicator failure completes the delivery without the hook.
    pub fn invoke(&mut self, invocation: DataInvocation, is_current: impl Fn() -> bool) {
        let event = self
            .event
            .as_ref()
            .expect("invocation has a prepared event");

        match invocation {
            DataInvocation::Indicators(indicators) => {
                // Staying attached releases each indicator result and error before the next step
                let updated = Python::attach(|_| {
                    let result = indicators
                        .iter()
                        .try_for_each(|indicator| event.update_indicator(indicator));
                    result.map_err(|e| log_error(&e)).is_ok()
                });

                if !updated {
                    self.stage = DataStage::Complete;
                }
            }
            DataInvocation::Recheck => {}
            DataInvocation::Hook(call) => {
                let name = call.name();
                call.call(
                    is_current,
                    |py| event.to_pyobject(py),
                    |e| log_error(&failure(name, &e)),
                );
            }
        }
    }
}

/// One step of a [`DataDelivery`], run while no access to the component is held.
pub enum DataInvocation {
    /// Updates the indicators registered for the event.
    Indicators(Vec<SharedActorIndicator>),
    /// Returns to the delivery loop, which checks the registration and lifecycle generation
    /// again.
    Recheck,
    /// Calls the hook for the event.
    Hook(HookCall),
}

impl Debug for DataInvocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Indicators(indicators) => f
                .debug_tuple(stringify!(Indicators))
                .field(&indicators.len())
                .finish(),
            Self::Recheck => f.write_str(stringify!(Recheck)),
            Self::Hook(call) => f.debug_tuple(stringify!(Hook)).field(call).finish(),
        }
    }
}

/// A component whose hooks run on a Python instance.
pub trait HookOwner: DataActorNative {
    /// Returns the weak reference to the Python instance, or `None` when none is set.
    ///
    /// Attaching to the Python interpreter can run finalizers, so the call that uses the
    /// reference upgrades it.
    fn instance(&self) -> Option<Rc<Py<PyWeakrefReference>>>;

    /// Returns the call to the Python hook `name`, which runs after the caller releases its
    /// access to the component.
    fn hook(&self, name: &'static str) -> Option<HookCall> {
        let owner = self.core().actor_id().inner();
        Some(HookCall::new(self.instance()?, owner, name))
    }
}

/// A Python hook call prepared under component access and run after that access is released.
#[derive(Clone, Debug)]
pub struct HookCall {
    instance: Rc<Py<PyWeakrefReference>>,
    owner: Ustr,
    name: &'static str,
}

impl HookCall {
    /// Creates a call to the hook `name` on the Python instance that `instance` references.
    ///
    /// `owner` names the component in the error for a collected instance.
    #[must_use]
    pub fn new(instance: Rc<Py<PyWeakrefReference>>, owner: Ustr, name: &'static str) -> Self {
        Self {
            instance,
            owner,
            name,
        }
    }

    /// Returns the hook name.
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Returns the name of the component that owns the Python instance.
    #[must_use]
    pub fn owner(&self) -> Ustr {
        self.owner
    }

    /// Calls the hook with the value `argument` returns, and passes a failure to `failed`.
    ///
    /// Attaches to the Python interpreter, so the caller must hold no access to the component.
    /// `failed` receives the error inside that attachment and drops it there. The argument, the
    /// hook result, and the error are therefore released before this returns, and their
    /// finalizers run before the next step is prepared. If conversion or method lookup
    /// invalidates the delivery, the resolved hook does not run.
    ///
    /// The call fails if:
    /// - The Python instance has been collected.
    /// - `argument` fails.
    /// - The hook is missing or raises.
    pub fn call(
        self,
        is_current: impl Fn() -> bool,
        argument: impl FnOnce(Python<'_>) -> PyResult<Py<PyAny>>,
        failed: impl FnOnce(PyErr),
    ) {
        self.invoke(
            |py, instance, name| {
                if !is_current() {
                    return Ok(());
                }

                let argument = argument(py)?;

                call_current_hook(py, instance, name, argument, Some(&is_current))?;
                Ok(())
            },
            failed,
        );
    }

    /// Passes the Python instance and the hook name to `invoke`, and returns its value. On a
    /// failure, returns the value that `failed` builds from the error.
    ///
    /// Attaches to the Python interpreter, so the caller must hold no access to the component.
    /// `invoke` and `failed` run inside that attachment. A Python object that they drop, which
    /// includes the error, is therefore released before this returns.
    ///
    /// The call fails if the Python instance has been collected or `invoke` fails.
    pub fn invoke<R>(
        self,
        invoke: impl FnOnce(Python<'_>, &Py<PyAny>, &'static str) -> PyResult<R>,
        failed: impl FnOnce(PyErr) -> R,
    ) -> R {
        Python::attach(|py| {
            let instance = upgrade_py_weakref(Some(&self.instance), &self.owner);

            let result = instance.and_then(|instance| {
                // The reference was attached, so a successful upgrade returns the instance
                let instance = instance.ok_or_else(|| {
                    to_pyruntime_err(format!("Python wrapper for {} is not attached", self.owner))
                })?;

                invoke(py, &instance, self.name)
            });

            result.unwrap_or_else(failed)
        })
    }
}

// Returns false if conversion or method lookup invalidated a queued hook
pub(super) fn call_current_hook(
    py: Python<'_>,
    instance: &Py<PyAny>,
    name: &'static str,
    argument: Py<PyAny>,
    is_current: Option<&dyn Fn() -> bool>,
) -> PyResult<bool> {
    if let Some(is_current) = is_current {
        if !is_current() {
            return Ok(false);
        }

        let hook = instance.bind(py).getattr(name)?;

        if !is_current() {
            return Ok(false);
        }

        hook.call1((argument,))?;
    } else {
        instance.call_method1(py, name, (argument,))?;
    }

    Ok(true)
}

/// Prepares a detached synchronous `on_component_state` hook for `component`.
///
/// Logs receipt and verifies `is_running()` while component access is held, then returns a
/// closure that invokes the Python hook after that access is released while rechecking
/// registration identity and lifecycle generation before invocation.
pub fn component_state_hook<T: HookOwner>(
    component: &T,
    event: &ComponentStateChanged,
) -> DetachedHook {
    log_received(&event);

    if !component.core().is_running() {
        log_not_running(&event);
        return Box::new(|| Ok(()));
    }

    let Some(call) = component.hook("on_component_state") else {
        return Box::new(|| Ok(()));
    };

    let event = event.clone();
    let actor_id = component.core().actor_id().inner();
    let snapshot = registration_snapshot(&actor_id);

    Box::new(move || {
        let mut error = None;
        call.call(
            || {
                snapshot.as_ref().is_none_or(|(identity, generation)| {
                    registration_is_current(&actor_id, identity, *generation)
                })
            },
            |py| event.to_pyobject(py),
            |e| error = Some(failure("on_component_state", &e)),
        );

        if let Some(e) = error {
            return Err(e);
        }

        Ok(())
    })
}

/// Calls the Python hook for `event` on `instance` under synchronous delivery.
///
/// The caller holds access to the component for the whole call. Does nothing when `instance` is
/// `Ok(None)`, which means that the component has no Python instance.
///
/// # Errors
///
/// Returns an error if `instance` is an error, the conversion fails, or the hook is missing or
/// raises.
pub fn call_data_hook<E: HookPayload>(
    instance: PyResult<Option<Py<PyAny>>>,
    event: &E,
) -> anyhow::Result<()> {
    let result = instance.and_then(|instance| {
        if let Some(instance) = instance {
            Python::attach(|py| instance.call_method1(py, E::HOOK, (event.to_pyobject(py)?,)))?;
        }

        Ok(())
    });

    result.map_err(|e| failure(E::HOOK, &e))
}

/// A data route payload that a Python hook receives.
pub trait HookPayload {
    /// The name of the Python hook.
    const HOOK: &'static str;

    /// Converts the payload to the argument of its hook.
    ///
    /// # Errors
    ///
    /// Returns an error if the conversion fails.
    fn to_pyobject(&self, py: Python<'_>) -> PyResult<Py<PyAny>>;
}

macro_rules! data_events {
    ($(
        $(#[$cfg:meta])?
        $variant:ident($payload:ty) => $hook:literal, |$py:ident, $event:ident| $convert:expr;
    )*) => {
        /// A data route payload copied for delivery to its Python hook.
        #[derive(Debug)]
        #[expect(
            clippy::large_enum_variant,
            reason = "the queue slot holds the copy inline, where its storage charge counts it"
        )]
        pub enum DataEvent {
            $($(#[$cfg])? $variant($payload),)*
        }

        impl DataEvent {
            fn new<E: CallbackPayload>(payload: &E) -> Option<Self> {
                let payload: &dyn Any = payload;

                $(
                    $(#[$cfg])?
                    if let Some(payload) = payload.downcast_ref::<$payload>() {
                        return Some(Self::$variant(Clone::clone(payload)));
                    }
                )*

                None
            }

            fn hook(&self) -> &'static str {
                match self {
                    $($(#[$cfg])? Self::$variant(_) => <$payload as HookPayload>::HOOK,)*
                }
            }

            fn to_pyobject(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
                match self {
                    $($(#[$cfg])? Self::$variant(event) => HookPayload::to_pyobject(event, py),)*
                }
            }

            fn payload(&self) -> &dyn Debug {
                match self {
                    $($(#[$cfg])? Self::$variant(event) => event,)*
                }
            }
        }

        $(
            $(#[$cfg])?
            impl HookPayload for $payload {
                const HOOK: &'static str = $hook;

                fn to_pyobject(&self, $py: Python<'_>) -> PyResult<Py<PyAny>> {
                    let $event = self;
                    $convert
                }
            }
        )*
    };
}

data_events! {
    Time(TimeEvent) => "on_time_event", |py, event| event.clone().into_py_any(py);
    Data(CustomData) => "on_data", |py, data| Ok(Py::new(py, data.clone())?.into_any());
    Signal(Signal) => "on_signal", |py, signal| signal.clone().into_py_any(py);
    ComponentState(ComponentStateChanged) => "on_component_state",
        |py, event| event.clone().into_py_any(py);
    QueueState(QueueStateChanged) => "on_queue_state", |py, event| event.clone().into_py_any(py);
    SocketState(SocketStateChanged) => "on_socket_state", |py, event| event.clone().into_py_any(py);
    Instrument(InstrumentAny) => "on_instrument",
        |py, instrument| instrument_any_to_pyobject(py, instrument.clone());
    BookDeltas(OrderBookDeltas) => "on_book_deltas", |py, deltas| deltas.clone().into_py_any(py);
    BookDepth(OrderBookDepth) => "on_book_depth", |py, depth| depth.clone().into_py_any(py);
    Book(OrderBook) => "on_book", |py, book| book.clone().into_py_any(py);
    Quote(QuoteTick) => "on_quote", |py, quote| quote.into_py_any(py);
    Trade(TradeTick) => "on_trade", |py, trade| trade.into_py_any(py);
    Bar(Bar) => "on_bar", |py, bar| bar.into_py_any(py);
    MarkPrice(MarkPriceUpdate) => "on_mark_price", |py, mark_price| mark_price.into_py_any(py);
    IndexPrice(IndexPriceUpdate) => "on_index_price",
        |py, index_price| index_price.into_py_any(py);
    FundingRate(FundingRateUpdate) => "on_funding_rate",
        |py, funding_rate| funding_rate.into_py_any(py);
    OptionGreeks(OptionGreeks) => "on_option_greeks", |py, greeks| greeks.into_py_any(py);
    OptionChain(OptionChainSlice) => "on_option_chain", |py, slice| slice.clone().into_py_any(py);
    InstrumentStatus(InstrumentStatus) => "on_instrument_status",
        |py, status| status.into_py_any(py);
    InstrumentClose(InstrumentClose) => "on_instrument_close", |py, close| close.into_py_any(py);
    #[cfg(feature = "defi")]
    Block(Block) => "on_block", |py, block| block.clone().into_py_any(py);
    #[cfg(feature = "defi")]
    Pool(Pool) => "on_pool", |py, pool| pool.clone().into_py_any(py);
    #[cfg(feature = "defi")]
    PoolSwap(PoolSwap) => "on_pool_swap", |py, swap| swap.clone().into_py_any(py);
    #[cfg(feature = "defi")]
    PoolLiquidityUpdate(PoolLiquidityUpdate) => "on_pool_liquidity_update",
        |py, update| update.clone().into_py_any(py);
    #[cfg(feature = "defi")]
    PoolFeeCollect(PoolFeeCollect) => "on_pool_fee_collect",
        |py, collect| collect.clone().into_py_any(py);
    #[cfg(feature = "defi")]
    PoolFlash(PoolFlash) => "on_pool_flash", |py, flash| flash.clone().into_py_any(py);
}

impl DataEvent {
    fn indicators(&self, core: &DataActorCore) -> Vec<SharedActorIndicator> {
        match self {
            Self::Quote(quote) => core.indicators_for_quotes(&quote.instrument_id),
            Self::Trade(trade) => core.indicators_for_trades(&trade.instrument_id),
            Self::Bar(bar) => core.indicators_for_bars(bar),
            _ => Vec::new(),
        }
    }

    fn update_indicator(&self, indicator: &SharedActorIndicator) -> anyhow::Result<()> {
        match self {
            Self::Quote(quote) => indicator.handle_quote(quote),
            Self::Trade(trade) => indicator.handle_trade(trade),
            Self::Bar(bar) => indicator.handle_bar(bar),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use pyo3::ffi::c_str;
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::current("never", &["convert", "lookup", "hook:payload"], None)]
    #[case::stale_at_entry("entry", &[], None)]
    #[case::invalidated_by_conversion("convert", &["convert"], None)]
    #[case::invalidated_by_lookup("lookup", &["convert", "lookup"], None)]
    #[case::lookup_raises("error", &["convert", "lookup"], Some("lookup failed"))]
    fn test_hook_call_rechecks_eligibility(
        #[case] stage: &str,
        #[case] expected_trace: &[&str],
        #[case] expected_error: Option<&str>,
    ) {
        Python::initialize();
        Python::attach(|py| {
            let module = PyModule::from_code(
                py,
                c_str!(
                    r#"
class Recipient:
    def __init__(self, stage):
        self.stage = stage
        self.current = stage != "entry"
        self.trace = []

    def convert(self):
        self.trace.append("convert")
        self.current = self.stage != "convert"
        return "payload"

    @property
    def on_signal(self):
        self.trace.append("lookup")
        if self.stage == "error":
            raise ValueError("lookup failed")
        self.current = self.stage != "lookup"
        return lambda value: self.trace.append("hook:" + value)
"#
                ),
                c_str!("recipient.py"),
                c_str!("recipient"),
            )
            .unwrap();
            let recipient = module
                .getattr("Recipient")
                .unwrap()
                .call1((stage,))
                .unwrap();
            let reference = PyWeakrefReference::new(&recipient).unwrap().unbind();
            let call = HookCall::new(Rc::new(reference), Ustr::from("ACTOR"), "on_signal");
            let mut error = None;

            call.call(
                || recipient.getattr("current").unwrap().extract().unwrap(),
                |_| Ok(recipient.call_method0("convert")?.unbind()),
                |e| error = Some(e.value(py).to_string()),
            );

            let trace: Vec<String> = recipient.getattr("trace").unwrap().extract().unwrap();
            assert_eq!(trace, expected_trace);
            assert_eq!(error.as_deref(), expected_error);
        });
    }
}
