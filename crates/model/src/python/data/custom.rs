// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this code except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

//! Python bindings and registration for [`CustomData`].

use std::{any::Any, collections::HashSet, fmt::Debug, sync::Arc};

use dashmap::{DashMap, mapref::entry::Entry};
use nautilus_core::{
    UnixNanos,
    python::{IntoPyObjectNautilusExt, to_pyvalue_err},
};
use parking_lot::RwLock;
use pyo3::{IntoPyObjectExt, basic::CompareOp, prelude::*, types::PyAny};

use crate::data::{
    CustomData, CustomDataTrait, DataType, HasTsInit, custom::parse_custom_data_from_json_bytes,
};

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl CustomData {
    /// A wrapper for custom data including its data type.
    ///
    /// The `data` field holds an `Arc` to a `CustomDataTrait` implementation,
    /// enabling cheap cloning when passing to Python (Arc clone is O(1)).
    /// Custom data is always Rust-defined (optionally with PyO3 bindings).
    #[new]
    #[pyo3(signature = (data_type, data))]
    fn py_new(py: Python<'_>, data_type: DataType, data: &Bound<'_, PyAny>) -> PyResult<Self> {
        let type_name = data_type.type_name();
        if let Some(arc) = try_extract_from_py(type_name, data) {
            return Ok(Self::new(arc, data_type));
        }

        let wrapper = PythonCustomDataWrapper::new(py, data)?;
        Ok(Self::new(Arc::new(wrapper), data_type))
    }

    #[getter]
    fn data(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.data.to_pyobject(py)
    }

    #[getter]
    fn data_type(&self) -> DataType {
        self.data_type.clone()
    }

    #[getter]
    fn ts_event(&self) -> u64 {
        self.data.ts_event().as_u64()
    }

    #[getter]
    fn ts_init(&self) -> u64 {
        self.data.ts_init().as_u64()
    }

    /// Serializes this `CustomData` to JSON bytes for roundtrip with `from_json_bytes`.
    fn to_json_bytes(&self) -> PyResult<Vec<u8>> {
        serde_json::to_vec(self).map_err(to_pyvalue_err)
    }

    #[expect(clippy::needless_pass_by_value)]
    fn __richcmp__(
        &self,
        other: pyo3::Bound<'_, PyAny>,
        op: CompareOp,
        py: Python<'_>,
    ) -> Py<PyAny> {
        if let Ok(other) = other.extract::<Self>() {
            match op {
                CompareOp::Eq => self.eq(&other).into_py_any_unwrap(py),
                CompareOp::Ne => self.ne(&other).into_py_any_unwrap(py),
                _ => py.NotImplemented(),
            }
        } else {
            py.NotImplemented()
        }
    }

    fn __repr__(&self) -> String {
        let type_name = self.data_type.type_name();
        let id = self
            .data_type
            .identifier()
            .map_or_default(|s| format!(", identifier={s:?}"));
        format!(
            "CustomData(data_type={type_name:?}{id}, ts_event={}, ts_init={})",
            self.data.ts_event().as_u64(),
            self.data.ts_init().as_u64()
        )
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl CustomData {
    /// Deserializes `CustomData` from JSON bytes (full `CustomData` format).
    #[classmethod]
    #[pyo3(name = "from_json_bytes")]
    fn py_from_json_bytes_py(
        _cls: &pyo3::Bound<'_, pyo3::types::PyType>,
        #[gen_stub(override_type(type_repr = "bytes"))] bytes: &[u8],
    ) -> PyResult<Self> {
        parse_custom_data_from_json_bytes(bytes).map_err(to_pyvalue_err)
    }
}

#[pyo3_stub_gen::derive::gen_stub_pyfunction(module = "nautilus_trader.model")]
#[pyfunction]
#[must_use]
pub fn custom_data_backend_kind(custom: &CustomData) -> &'static str {
    if custom
        .data
        .as_any()
        .downcast_ref::<PythonCustomDataWrapper>()
        .is_some()
    {
        "python"
    } else {
        "native"
    }
}

fn intern_type_name_static(name: String) -> &'static str {
    static INTERNER: std::sync::OnceLock<RwLock<HashSet<&'static str>>> =
        std::sync::OnceLock::new();
    let set = INTERNER.get_or_init(|| RwLock::new(HashSet::new()));

    let guard = set.read();
    if let Some(&existing) = guard.get(name.as_str()) {
        return existing;
    }

    drop(guard);

    let mut guard = set.write();
    if let Some(&existing) = guard.get(name.as_str()) {
        return existing;
    }

    let leaked: &'static str = Box::leak(name.into_boxed_str());
    guard.insert(leaked);
    leaked
}

/// Wraps a Python custom data object so it can participate in the Rust data
/// pipeline as an `Arc<dyn CustomDataTrait>`.
///
/// Holds a reference to the Python object and delegates trait methods via the
/// Python GIL. `ts_event`, `ts_init`, and `type_name` are cached at construction
/// to avoid GIL acquisition in the hot path (e.g., data sorting, message routing).
pub struct PythonCustomDataWrapper {
    /// The Python object implementing the custom data interface.
    py_object: Py<PyAny>,
    /// Cached `ts_event` value (extracted once at construction).
    cached_ts_event: UnixNanos,
    /// Cached `ts_init` value (extracted once at construction).
    cached_ts_init: UnixNanos,
    /// Cached type name (extracted once at construction).
    cached_type_name: String,
    /// Leaked static string for `type_name()` return (required by trait signature).
    cached_type_name_static: &'static str,
}

impl PythonCustomDataWrapper {
    /// Creates a new wrapper from a Python custom data object.
    ///
    /// Extracts and caches `ts_event`, `ts_init`, and the type name from the Python object.
    ///
    /// # Errors
    /// Returns an error if required attributes cannot be extracted from the Python object.
    pub fn new(_py: Python<'_>, py_object: &Bound<'_, PyAny>) -> PyResult<Self> {
        // Extract ts_event
        let ts_event: u64 = py_object.getattr("ts_event")?.extract()?;
        let ts_event = UnixNanos::from(ts_event);

        // Extract ts_init
        let ts_init: u64 = py_object.getattr("ts_init")?.extract()?;
        let ts_init = UnixNanos::from(ts_init);

        // Get type name from class
        let data_class = py_object.get_type();
        let type_name: String = if data_class.hasattr("type_name_static")? {
            data_class.call_method0("type_name_static")?.extract()?
        } else {
            data_class.getattr("__name__")?.extract()?
        };

        // Intern so we only store one static copy per distinct type name
        let type_name_static: &'static str = intern_type_name_static(type_name.clone());

        Ok(Self {
            py_object: py_object.clone().unbind(),
            cached_ts_event: ts_event,
            cached_ts_init: ts_init,
            cached_type_name: type_name,
            cached_type_name_static: type_name_static,
        })
    }

    /// Returns a reference to the underlying Python object.
    #[must_use]
    pub fn py_object(&self) -> &Py<PyAny> {
        &self.py_object
    }

    /// Returns the cached type name.
    #[must_use]
    pub fn get_type_name(&self) -> &str {
        &self.cached_type_name
    }
}

impl Clone for PythonCustomDataWrapper {
    fn clone(&self) -> Self {
        Python::attach(|py| Self {
            py_object: self.py_object.clone_ref(py),
            cached_ts_event: self.cached_ts_event,
            cached_ts_init: self.cached_ts_init,
            cached_type_name: self.cached_type_name.clone(),
            cached_type_name_static: self.cached_type_name_static,
        })
    }
}

impl Debug for PythonCustomDataWrapper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(PythonCustomDataWrapper))
            .field("py_object", &self.py_object)
            .field("type_name", &self.cached_type_name)
            .field("type_name_static", &self.cached_type_name_static)
            .field("ts_event", &self.cached_ts_event)
            .field("ts_init", &self.cached_ts_init)
            .finish()
    }
}

impl HasTsInit for PythonCustomDataWrapper {
    fn ts_init(&self) -> UnixNanos {
        self.cached_ts_init
    }
}

impl CustomDataTrait for PythonCustomDataWrapper {
    fn type_name(&self) -> &'static str {
        self.cached_type_name_static
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn ts_event(&self) -> UnixNanos {
        self.cached_ts_event
    }

    fn to_json(&self) -> anyhow::Result<String> {
        Python::attach(|py| {
            let obj = self.py_object.bind(py);
            // Call to_json() on the Python object if available
            if obj.hasattr("to_json")? {
                let json_str: String = obj.call_method0("to_json")?.extract()?;
                Ok(json_str)
            } else {
                // Fallback: use Python's json module
                let json_module = py.import("json")?;

                // Try to get a dict representation
                let dict = if obj.hasattr("__dict__")? {
                    obj.getattr("__dict__")?
                } else {
                    anyhow::bail!("Python object has no to_json() method or __dict__ attribute");
                };

                let json_str: String = json_module.call_method1("dumps", (dict,))?.extract()?;
                Ok(json_str)
            }
        })
    }

    fn clone_arc(&self) -> Arc<dyn CustomDataTrait> {
        Arc::new(self.clone())
    }

    fn eq_arc(&self, other: &dyn CustomDataTrait) -> bool {
        // Equality by Python object identity only, to avoid false equality when two
        // distinct Python objects share the same type name and timestamps.
        if let Some(other_wrapper) = other.as_any().downcast_ref::<Self>() {
            Python::attach(|py| {
                let a = self.py_object.bind(py);
                let b = other_wrapper.py_object.bind(py);
                if a.is(b) {
                    return true;
                }

                a.eq(b).unwrap_or(false)
            })
        } else {
            false
        }
    }

    fn to_pyobject(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        // Return the underlying Python object directly
        Ok(self.py_object.clone_ref(py))
    }
}

fn python_data_classes() -> &'static DashMap<String, Py<PyAny>> {
    static PYTHON_DATA_CLASSES: std::sync::OnceLock<DashMap<String, Py<PyAny>>> =
        std::sync::OnceLock::new();
    PYTHON_DATA_CLASSES.get_or_init(DashMap::new)
}

pub fn register_python_data_class(type_name: &str, data_class: &Bound<'_, PyAny>) {
    python_data_classes().insert(type_name.to_string(), data_class.clone().unbind());
}

#[must_use]
pub fn get_python_data_class(py: Python<'_>, type_name: &str) -> Option<Py<PyAny>> {
    python_data_classes()
        .get(type_name)
        .map(|entry| entry.value().clone_ref(py))
}

/// Reconstructs a Python custom data instance from type name and JSON.
///
/// # Errors
///
/// Returns an error if no class is registered for `type_name` or JSON parsing fails.
pub fn reconstruct_python_custom_data(
    py: Python<'_>,
    type_name: &str,
    json: &str,
) -> PyResult<Py<PyAny>> {
    let data_class = get_python_data_class(py, type_name).ok_or_else(|| {
        nautilus_core::python::to_pyruntime_err(format!(
            "No registered Python class for custom data type `{type_name}`"
        ))
    })?;

    let json_module = py.import("json")?;
    let payload = json_module.call_method1("loads", (json,))?;
    data_class
        .bind(py)
        .call_method1("from_json", (payload,))
        .map(Bound::unbind)
}

/// Converts a cloneable PyO3-backed custom data value into a Python object.
///
/// This is intended for `#[pyclass]` custom data types, where PyO3 already
/// provides `IntoPyObject` for owned values.
///
/// # Errors
///
/// Returns an error if PyO3 conversion fails.
pub fn clone_pyclass_to_pyobject<T>(value: &T, py: Python<'_>) -> PyResult<Py<PyAny>>
where
    T: Clone,
    for<'py> T: pyo3::IntoPyObject<'py, Error = pyo3::PyErr>,
{
    value.clone().into_py_any(py)
}

pub type PyExtractor = Box<
    dyn for<'a> Fn(&pyo3::Bound<'a, pyo3::PyAny>) -> Option<Arc<dyn CustomDataTrait>> + Send + Sync,
>;

fn py_extractors() -> &'static DashMap<String, PyExtractor> {
    static PY_EXTRACTORS: std::sync::OnceLock<DashMap<String, PyExtractor>> =
        std::sync::OnceLock::new();
    PY_EXTRACTORS.get_or_init(DashMap::new)
}

/// Registers a `PyExtractor` for the given custom data type name.
/// Used by `CustomData` constructor to convert Python objects to `Arc<dyn CustomDataTrait>`.
///
/// # Errors
/// Returns an error if the type is already registered.
pub fn register_py_extractor(type_name: &str, extractor: PyExtractor) -> Result<(), anyhow::Error> {
    let reg = py_extractors();
    match reg.entry(type_name.to_string()) {
        Entry::Occupied(_) => {
            anyhow::bail!(
                "Custom data type \"{type_name}\" is already registered for Python extraction"
            );
        }
        Entry::Vacant(v) => {
            v.insert(extractor);
            Ok(())
        }
    }
}

/// Registers a `PyExtractor` for the given custom data type name if not already registered.
/// If the type is already registered, returns `Ok(())` without overwriting (idempotent).
/// Use this where repeated registration can occur (e.g. module init).
///
/// Does not return an error (idempotent insert into `DashMap`).
#[allow(
    clippy::missing_errors_doc,
    reason = "idempotent registration only inserts into a DashMap"
)]
pub fn ensure_py_extractor_registered(
    type_name: &str,
    extractor: PyExtractor,
) -> Result<(), anyhow::Error> {
    let reg = py_extractors();
    reg.entry(type_name.to_string())
        .or_insert_with(|| extractor);
    Ok(())
}

/// Tries to extract `Arc<dyn CustomDataTrait>` from a Python object using the registered extractor.
/// Returns None if no extractor is registered or extraction fails.
#[must_use]
pub fn try_extract_from_py(
    type_name: &str,
    obj: &pyo3::Bound<'_, pyo3::PyAny>,
) -> Option<Arc<dyn CustomDataTrait>> {
    let reg = py_extractors();
    let entry = reg.get(type_name)?;
    let extractor = entry.value();
    extractor(obj)
}

type RustExtractorFactory = Box<dyn Fn() -> PyExtractor + Send + Sync>;

fn rust_extractor_factories() -> &'static DashMap<String, RustExtractorFactory> {
    static RUST_EXTRACTOR_FACTORIES: std::sync::OnceLock<DashMap<String, RustExtractorFactory>> =
        std::sync::OnceLock::new();
    RUST_EXTRACTOR_FACTORIES.get_or_init(DashMap::new)
}

type RustClassCheck = Box<dyn Fn(&pyo3::Bound<'_, pyo3::PyAny>) -> bool + Send + Sync>;

fn rust_class_checks() -> &'static DashMap<String, RustClassCheck> {
    static RUST_CLASS_CHECKS: std::sync::OnceLock<DashMap<String, RustClassCheck>> =
        std::sync::OnceLock::new();
    RUST_CLASS_CHECKS.get_or_init(DashMap::new)
}

/// Registers a factory that produces a `PyExtractor` for the given type name.
/// Crates (e.g. persistence) call this at load time for each Rust custom data type.
/// When `register_custom_data_class(cls)` is called with that type's class, the factory is invoked
/// and the extractor is registered in the main `PyExtractor` registry.
///
/// # Errors
/// Returns an error if the type name is already registered.
pub fn register_rust_extractor_factory(
    type_name: &str,
    factory: RustExtractorFactory,
) -> Result<(), anyhow::Error> {
    let reg = rust_extractor_factories();
    match reg.entry(type_name.to_string()) {
        Entry::Occupied(_) => {
            anyhow::bail!("Rust extractor factory for \"{type_name}\" is already registered");
        }
        Entry::Vacant(v) => {
            v.insert(factory);
            Ok(())
        }
    }
}

/// Registers a factory that produces a `PyExtractor` for the given type name if not already
/// registered. If the type is already registered, returns `Ok(())` without overwriting (idempotent).
/// Use this where repeated registration can occur (e.g. module load).
///
/// Does not return an error (idempotent insert into `DashMap`).
#[allow(
    clippy::missing_errors_doc,
    reason = "idempotent registration only inserts into a DashMap"
)]
pub fn ensure_rust_extractor_factory_registered(
    type_name: &str,
    factory: RustExtractorFactory,
) -> Result<(), anyhow::Error> {
    let reg = rust_extractor_factories();
    reg.entry(type_name.to_string()).or_insert_with(|| factory);
    Ok(())
}

/// Registers a Rust custom data type for Python extraction. Call once per type at module load
/// (e.g. in the persistence PyO3 module). Uses [`register_rust_extractor_factory`] with a
/// factory that builds the extractor for `T`.
///
/// # Errors
/// Returns an error if the type name is already registered.
pub fn register_rust_extractor<T>() -> Result<(), anyhow::Error>
where
    T: CustomDataTrait
        + pyo3::PyTypeInfo
        + for<'a, 'py> pyo3::FromPyObject<'a, 'py>
        + Send
        + Sync
        + 'static,
{
    let type_name = T::type_name_static();
    ensure_rust_class_registered::<T>(type_name);

    let factory: RustExtractorFactory = Box::new(|| {
        Box::new(|obj: &pyo3::Bound<'_, pyo3::PyAny>| {
            obj.extract::<T>()
                .ok()
                .map(|x| Arc::new(x) as Arc<dyn CustomDataTrait>)
        })
    });

    register_rust_extractor_factory(type_name, factory)
}

/// Registers a Rust custom data type for Python extraction if not already registered.
/// If the type is already registered, returns `Ok(())` without overwriting (idempotent).
/// Use this where repeated registration can occur (e.g. module load).
///
/// Does not return an error (idempotent insert into `DashMap`).
#[allow(
    clippy::missing_errors_doc,
    reason = "idempotent registration only inserts into a DashMap"
)]
pub fn ensure_rust_extractor_registered<T>() -> Result<(), anyhow::Error>
where
    T: CustomDataTrait
        + pyo3::PyTypeInfo
        + for<'a, 'py> pyo3::FromPyObject<'a, 'py>
        + Send
        + Sync
        + 'static,
{
    let type_name = T::type_name_static();
    ensure_rust_class_registered::<T>(type_name);

    let factory: RustExtractorFactory = Box::new(|| {
        Box::new(|obj: &pyo3::Bound<'_, pyo3::PyAny>| {
            obj.extract::<T>()
                .ok()
                .map(|x| Arc::new(x) as Arc<dyn CustomDataTrait>)
        })
    });

    ensure_rust_extractor_factory_registered(type_name, factory)
}

/// Calls the registered factory for the given type name and returns the extractor, if any.
#[must_use]
pub fn get_rust_extractor(type_name: &str) -> Option<PyExtractor> {
    let reg = rust_extractor_factories();
    let factory_ref = reg.get(type_name)?;
    Some(factory_ref.value()())
}

// Returns `true` when a Rust type registered with a different PyO3 class uses `type_name`
#[must_use]
pub(crate) fn conflicts_with_rust_class(
    type_name: &str,
    data_class: &pyo3::Bound<'_, pyo3::PyAny>,
) -> bool {
    rust_class_checks()
        .get(type_name)
        .is_some_and(|check| !check.value()(data_class))
}

fn ensure_rust_class_registered<T: pyo3::PyTypeInfo>(type_name: &str) {
    rust_class_checks()
        .entry(type_name.to_string())
        .or_insert_with(|| Box::new(|data_class| data_class.is(T::type_object(data_class.py()))));
}
