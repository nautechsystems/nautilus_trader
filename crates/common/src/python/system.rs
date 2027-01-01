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

use indexmap::IndexMap;
use nautilus_core::{
    UUID4, UnixNanos,
    python::{IntoPyObjectNautilusExt, to_pytype_err, to_pyvalue_err},
};
use nautilus_model::identifiers::{
    ActorId, ClientId, ComponentId, ExecAlgorithmId, StrategyId, TraderId, Venue,
};
use pyo3::{basic::CompareOp, prelude::*};
use ustr::Ustr;

use crate::{
    enums::ComponentState,
    messages::system::{
        ComponentStateChanged, QueueCondition, QueueState, QueueStateChanged, ReconnectSocket,
        SocketState, SocketStateChanged, socket_endpoint,
    },
    runner::SystemChannel,
};

/// Extracts a [`ComponentId`] from a Python `ComponentId`, `ActorId`, `StrategyId`, or
/// `ExecAlgorithmId`.
///
/// # Errors
///
/// Returns an error if `value` is none of those identifier types.
pub fn extract_component_id(value: &Bound<'_, PyAny>) -> PyResult<ComponentId> {
    if let Ok(component_id) = value.extract::<ComponentId>() {
        Ok(component_id)
    } else if let Ok(actor_id) = value.extract::<ActorId>() {
        Ok(ComponentId::from(actor_id))
    } else if let Ok(strategy_id) = value.extract::<StrategyId>() {
        Ok(ComponentId::from(strategy_id))
    } else if let Ok(exec_algorithm_id) = value.extract::<ExecAlgorithmId>() {
        Ok(ComponentId::from(exec_algorithm_id))
    } else {
        Err(to_pytype_err(
            "expected ComponentId, ActorId, StrategyId, or ExecAlgorithmId",
        ))
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl SystemChannel {
    const fn __hash__(&self) -> isize {
        *self as isize
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl QueueCondition {
    const fn __hash__(&self) -> isize {
        *self as isize
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl QueueState {
    const fn __hash__(&self) -> isize {
        *self as isize
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl SocketState {
    const fn __hash__(&self) -> isize {
        *self as isize
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl ReconnectSocket {
    /// Command requesting reconnect of one socket endpoint owned by one client.
    #[new]
    fn py_new(
        trader_id: TraderId,
        client_id: ClientId,
        endpoint: &str,
        ts_init: u64,
    ) -> PyResult<Self> {
        Ok(Self::new(
            trader_id,
            client_id,
            socket_endpoint(endpoint).map_err(to_pyvalue_err)?,
            UnixNanos::from(ts_init),
        ))
    }

    fn __richcmp__(&self, other: &Self, op: CompareOp, py: Python<'_>) -> Py<PyAny> {
        match op {
            CompareOp::Eq => self.eq(other).into_py_any_unwrap(py),
            CompareOp::Ne => self.ne(other).into_py_any_unwrap(py),
            _ => py.NotImplemented(),
        }
    }

    fn __repr__(&self) -> String {
        self.to_string()
    }

    #[getter]
    const fn trader_id(&self) -> TraderId {
        self.trader_id
    }

    #[getter]
    const fn client_id(&self) -> ClientId {
        self.client_id
    }

    #[getter]
    fn endpoint(&self) -> &str {
        self.endpoint.as_str()
    }

    #[getter]
    const fn ts_init(&self) -> u64 {
        self.ts_init.as_u64()
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl ComponentStateChanged {
    /// Represents an event which includes information on the state of a component.
    #[new]
    #[expect(clippy::too_many_arguments)]
    fn py_new(
        trader_id: TraderId,
        #[gen_stub(override_type(
            type_repr = "model.ComponentId | model.ActorId | model.StrategyId | model.ExecAlgorithmId"
        ))]
        component_id: &Bound<'_, PyAny>,
        component_type: &str,
        state: ComponentState,
        #[gen_stub(override_type(type_repr = "dict[str, str]"))] config: IndexMap<String, String>,
        event_id: UUID4,
        ts_event: u64,
        ts_init: u64,
    ) -> PyResult<Self> {
        let component_id = extract_component_id(component_id)?;
        Ok(Self::new(
            trader_id,
            component_id.inner(),
            Ustr::from(component_type),
            state,
            config,
            event_id,
            UnixNanos::from(ts_event),
            UnixNanos::from(ts_init),
        ))
    }

    fn __richcmp__(&self, other: &Self, op: CompareOp, py: Python<'_>) -> Py<PyAny> {
        match op {
            CompareOp::Eq => self.eq(other).into_py_any_unwrap(py),
            CompareOp::Ne => self.ne(other).into_py_any_unwrap(py),
            _ => py.NotImplemented(),
        }
    }

    fn __repr__(&self) -> String {
        self.to_string()
    }

    #[getter]
    #[pyo3(name = "trader_id")]
    const fn py_trader_id(&self) -> TraderId {
        self.trader_id
    }

    #[getter]
    #[pyo3(name = "component_id")]
    fn py_component_id(&self) -> ComponentId {
        ComponentId::from(self.component_id.as_str())
    }

    #[getter]
    #[pyo3(name = "component_type")]
    fn py_component_type(&self) -> &str {
        self.component_type.as_str()
    }

    #[getter]
    #[pyo3(name = "state")]
    const fn py_state(&self) -> ComponentState {
        self.state
    }

    #[getter]
    #[pyo3(name = "config")]
    fn py_config(&self) -> IndexMap<String, String> {
        self.config.clone()
    }

    #[getter]
    #[pyo3(name = "event_id")]
    const fn py_event_id(&self) -> UUID4 {
        self.event_id
    }

    #[getter]
    #[pyo3(name = "ts_event")]
    const fn py_ts_event(&self) -> u64 {
        self.ts_event.as_u64()
    }

    #[getter]
    #[pyo3(name = "ts_init")]
    const fn py_ts_init(&self) -> u64 {
        self.ts_init.as_u64()
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl QueueStateChanged {
    /// Represents an event where a runner queue pressure condition has changed.
    #[new]
    #[expect(clippy::too_many_arguments)]
    fn py_new(
        trader_id: TraderId,
        channel: SystemChannel,
        condition: QueueCondition,
        state: QueueState,
        queue_depth: usize,
        mean_dispatch_ns: u64,
        event_id: UUID4,
        ts_event: u64,
        ts_init: u64,
    ) -> Self {
        Self::new(
            trader_id,
            channel,
            condition,
            state,
            queue_depth,
            mean_dispatch_ns,
            event_id,
            UnixNanos::from(ts_event),
            UnixNanos::from(ts_init),
        )
    }

    fn __richcmp__(&self, other: &Self, op: CompareOp, py: Python<'_>) -> Py<PyAny> {
        match op {
            CompareOp::Eq => self.eq(other).into_py_any_unwrap(py),
            CompareOp::Ne => self.ne(other).into_py_any_unwrap(py),
            _ => py.NotImplemented(),
        }
    }

    fn __repr__(&self) -> String {
        self.to_string()
    }

    #[getter]
    #[pyo3(name = "trader_id")]
    const fn py_trader_id(&self) -> TraderId {
        self.trader_id
    }

    #[getter]
    #[pyo3(name = "channel")]
    const fn py_channel(&self) -> SystemChannel {
        self.channel
    }

    #[getter]
    #[pyo3(name = "condition")]
    const fn py_condition(&self) -> QueueCondition {
        self.condition
    }

    #[getter]
    #[pyo3(name = "state")]
    const fn py_state(&self) -> QueueState {
        self.state
    }

    #[getter]
    #[pyo3(name = "queue_depth")]
    const fn py_queue_depth(&self) -> usize {
        self.queue_depth
    }

    #[getter]
    #[pyo3(name = "mean_dispatch_ns")]
    const fn py_mean_dispatch_ns(&self) -> u64 {
        self.mean_dispatch_ns
    }

    #[getter]
    #[pyo3(name = "event_id")]
    const fn py_event_id(&self) -> UUID4 {
        self.event_id
    }

    #[getter]
    #[pyo3(name = "ts_event")]
    const fn py_ts_event(&self) -> u64 {
        self.ts_event.as_u64()
    }

    #[getter]
    #[pyo3(name = "ts_init")]
    const fn py_ts_init(&self) -> u64 {
        self.ts_init.as_u64()
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl SocketStateChanged {
    /// Represents an event where a socket transport state has changed.
    #[new]
    #[expect(clippy::too_many_arguments)]
    fn py_new(
        trader_id: TraderId,
        client_id: ClientId,
        venue: Option<Venue>,
        endpoint: &str,
        state: SocketState,
        event_id: UUID4,
        ts_event: u64,
        ts_init: u64,
    ) -> Self {
        Self::new(
            trader_id,
            client_id,
            venue,
            Ustr::from(endpoint),
            state,
            event_id,
            UnixNanos::from(ts_event),
            UnixNanos::from(ts_init),
        )
    }

    fn __richcmp__(&self, other: &Self, op: CompareOp, py: Python<'_>) -> Py<PyAny> {
        match op {
            CompareOp::Eq => self.eq(other).into_py_any_unwrap(py),
            CompareOp::Ne => self.ne(other).into_py_any_unwrap(py),
            _ => py.NotImplemented(),
        }
    }

    fn __repr__(&self) -> String {
        self.to_string()
    }

    #[getter]
    #[pyo3(name = "trader_id")]
    const fn py_trader_id(&self) -> TraderId {
        self.trader_id
    }

    #[getter]
    #[pyo3(name = "client_id")]
    const fn py_client_id(&self) -> ClientId {
        self.client_id
    }

    #[getter]
    #[pyo3(name = "venue")]
    const fn py_venue(&self) -> Option<Venue> {
        self.venue
    }

    #[getter]
    #[pyo3(name = "endpoint")]
    fn py_endpoint(&self) -> &str {
        self.endpoint.as_str()
    }

    #[getter]
    #[pyo3(name = "state")]
    const fn py_state(&self) -> SocketState {
        self.state
    }

    #[getter]
    #[pyo3(name = "event_id")]
    const fn py_event_id(&self) -> UUID4 {
        self.event_id
    }

    #[getter]
    #[pyo3(name = "ts_event")]
    const fn py_ts_event(&self) -> u64 {
        self.ts_event.as_u64()
    }

    #[getter]
    #[pyo3(name = "ts_init")]
    const fn py_ts_init(&self) -> u64 {
        self.ts_init.as_u64()
    }
}

#[cfg(test)]
mod tests {
    use pyo3::exceptions::{PyTypeError, PyValueError};
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn component_state_changed_python_constructor_accepts_component_identifier_types() {
        Python::initialize();
        let trader_id = TraderId::from("TRADER-001");
        let event_id = UUID4::new();
        let config = IndexMap::from([("mode".to_string(), "live".to_string())]);

        Python::attach(|py| {
            let component = Py::new(py, ComponentId::from("MyComponent-001")).unwrap();
            let actor = Py::new(py, ActorId::from("MyActor-001")).unwrap();
            let strategy = Py::new(py, StrategyId::from("MyStrategy-001")).unwrap();
            let algorithm = Py::new(py, ExecAlgorithmId::from("TWAP")).unwrap();

            for (id_obj, expected_id) in [
                (component.into_any(), "MyComponent-001"),
                (actor.into_any(), "MyActor-001"),
                (strategy.into_any(), "MyStrategy-001"),
                (algorithm.into_any(), "TWAP"),
            ] {
                let event = ComponentStateChanged::py_new(
                    trader_id,
                    id_obj.bind(py),
                    "MyStrategy",
                    ComponentState::Running,
                    config.clone(),
                    event_id,
                    11,
                    13,
                )
                .unwrap();

                assert_eq!(event.py_trader_id(), trader_id);
                assert_eq!(event.py_component_id(), ComponentId::from(expected_id));
                assert_eq!(event.py_component_type(), "MyStrategy");
                assert_eq!(event.py_state(), ComponentState::Running);
                assert_eq!(event.py_config(), config);
                assert_eq!(event.py_event_id(), event_id);
                assert_eq!(event.py_ts_event(), 11);
                assert_eq!(event.py_ts_init(), 13);
            }

            let invalid = "not-an-id".into_pyobject(py).unwrap().into_any();
            let error = ComponentStateChanged::py_new(
                trader_id,
                &invalid,
                "MyStrategy",
                ComponentState::Running,
                IndexMap::new(),
                event_id,
                11,
                13,
            )
            .unwrap_err();
            assert!(error.is_instance_of::<PyTypeError>(py));
        });
    }

    #[rstest]
    fn reconnect_socket_python_constructor_assigns_all_fields() {
        let trader_id = TraderId::from("TRADER-001");
        let client_id = ClientId::from("POLYMARKET");
        let command =
            ReconnectSocket::py_new(trader_id, client_id, "polymarket-market-streams", 11).unwrap();

        assert_eq!(command.trader_id, trader_id);
        assert_eq!(command.client_id, client_id);
        assert_eq!(command.endpoint, "polymarket-market-streams");
        assert_eq!(command.ts_init, UnixNanos::from(11));
    }

    #[rstest]
    fn reconnect_socket_python_constructor_rejects_raw_urls() {
        pyo3::Python::initialize();
        let trader_id = TraderId::from("TRADER-001");
        let client_id = ClientId::from("POLYMARKET");

        Python::attach(|py| {
            let command_error = ReconnectSocket::py_new(
                trader_id,
                client_id,
                "wss://user:secret@example.com/feed",
                11,
            )
            .unwrap_err();

            assert!(command_error.is_instance_of::<PyValueError>(py));
            assert_eq!(
                command_error.value(py).to_string(),
                "Socket endpoint must contain only ASCII letters, digits, '.', '-', or '_'",
            );
        });
    }
}
