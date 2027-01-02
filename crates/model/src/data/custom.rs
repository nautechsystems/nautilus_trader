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

use std::{any::Any, fmt::Debug, sync::Arc};

use dashmap::{DashMap, mapref::entry::Entry};
use nautilus_core::UnixNanos;
#[cfg(feature = "python")]
use pyo3::prelude::*;
use serde::{Serialize, Serializer};

use crate::data::{Data, DataType, HasTsInit};
#[cfg(feature = "python")]
pub use crate::python::data::custom::{
    PythonCustomDataWrapper, clone_pyclass_to_pyobject, get_python_data_class,
    reconstruct_python_custom_data, register_python_data_class,
};

/// Trait for typed custom data that can be used within the Nautilus domain model.
pub trait CustomDataTrait: HasTsInit + Send + Sync + Debug {
    /// Returns the type name for the custom data.
    fn type_name(&self) -> &'static str;

    /// Returns the data as a `dyn Any` for downcasting.
    fn as_any(&self) -> &dyn Any;

    /// Returns the event timestamp (when the data occurred).
    fn ts_event(&self) -> UnixNanos;

    /// Serializes the custom data to a JSON string.
    ///
    /// # Errors
    /// Returns an error if JSON serialization fails.
    fn to_json(&self) -> anyhow::Result<String>;

    /// Python-facing JSON serialization. Default implementation forwards to `to_json`.
    /// Override if a different behavior is needed for the Python API.
    ///
    /// # Errors
    /// Returns an error if JSON serialization fails.
    fn to_json_py(&self) -> anyhow::Result<String> {
        self.to_json()
    }

    /// Returns a cloned Arc of the custom data.
    fn clone_arc(&self) -> Arc<dyn CustomDataTrait>;

    /// Returns whether the custom data is equal to another.
    fn eq_arc(&self, other: &dyn CustomDataTrait) -> bool;

    /// Converts the custom data to a Python object.
    ///
    /// # Errors
    /// Returns an error if PyO3 conversion fails.
    #[cfg(feature = "python")]
    fn to_pyobject(&self, _py: Python<'_>) -> PyResult<Py<PyAny>> {
        Err(nautilus_core::python::to_pytype_err(format!(
            "to_pyobject not implemented for {}",
            self.type_name()
        )))
    }

    /// Returns the type name used in serialized form (e.g. in the `"type"` field).
    #[must_use]
    fn type_name_static() -> &'static str
    where
        Self: Sized,
    {
        std::any::type_name::<Self>()
    }

    /// Deserializes from a JSON value into an Arc'd trait object.
    ///
    /// # Errors
    /// Returns an error if JSON deserialization fails.
    fn from_json(_value: serde_json::Value) -> anyhow::Result<Arc<dyn CustomDataTrait>>
    where
        Self: Sized,
    {
        anyhow::bail!(
            "from_json not implemented for {}",
            std::any::type_name::<Self>()
        )
    }
}

/// Registers a custom data type for JSON deserialization. When `Data::deserialize`
/// sees the type name returned by `T::type_name_static()`, it will call `T::from_json`.
///
/// # Errors
/// Returns an error if the type is already registered.
pub fn register_custom_data_json<T: CustomDataTrait + Sized>() -> anyhow::Result<()> {
    let type_name = T::type_name_static();
    register_json_deserializer(type_name, Box::new(|value| T::from_json(value)))
}

/// Registers a custom data type for JSON deserialization if not already registered.
/// Idempotent: safe to call multiple times for the same type (e.g. module init).
///
/// Does not return an error (idempotent insert into `DashMap`).
#[allow(
    clippy::missing_errors_doc,
    reason = "idempotent registration only inserts into a DashMap"
)]
pub fn ensure_custom_data_json_registered<T: CustomDataTrait + Sized>() -> anyhow::Result<()> {
    let type_name = T::type_name_static();
    ensure_json_deserializer_registered(type_name, Box::new(|value| T::from_json(value)))
}

/// A wrapper for custom data including its data type.
///
/// The `data` field holds an [`Arc`] to a [`CustomDataTrait`] implementation,
/// enabling cheap cloning when passing to Python (Arc clone is O(1)).
/// Custom data is always Rust-defined (optionally with PyO3 bindings).
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.model")
)]
#[cfg_attr(
    feature = "python",
    pyclass(module = "nautilus_trader.model", name = "CustomData", from_py_object)
)]
#[derive(Clone, Debug)]
pub struct CustomData {
    /// The actual data object implementing [`CustomDataTrait`].
    pub data: Arc<dyn CustomDataTrait>,
    /// The data type metadata.
    pub data_type: DataType,
}

impl CustomData {
    /// Creates a new [`CustomData`] instance from an [`Arc`]'d [`CustomDataTrait`],
    /// deriving the data type from the inner type name.
    pub fn from_arc(arc: Arc<dyn CustomDataTrait>) -> Self {
        let data_type = DataType::new(arc.type_name(), None, None);

        Self {
            data: arc,
            data_type,
        }
    }

    /// Creates a new [`CustomData`] instance with explicit data type metadata.
    ///
    /// Use this when the data type must come from external metadata (e.g. Parquet),
    /// rather than being derived from the inner type name.
    pub fn new(data: Arc<dyn CustomDataTrait>, data_type: DataType) -> Self {
        Self { data, data_type }
    }
}

impl PartialEq for CustomData {
    fn eq(&self, other: &Self) -> bool {
        self.data.eq_arc(other.data.as_ref()) && self.data_type == other.data_type
    }
}

impl HasTsInit for CustomData {
    fn ts_init(&self) -> UnixNanos {
        self.data.ts_init()
    }
}

impl CustomData {
    /// Deserializes `CustomData` from JSON bytes (full `CustomData` format with type and `data_type`).
    ///
    /// # Errors
    ///
    /// Returns an error if the bytes are not valid JSON or do not represent `CustomData`.
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, serde_json::Error> {
        let data: Data = serde_json::from_slice(bytes)?;
        match data {
            Data::Custom(custom) => Ok(custom),
            _ => Err(serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "JSON does not represent CustomData",
            ))),
        }
    }
}

/// Canonical JSON envelope for `CustomData`. All serialized `CustomData` uses this shape so
/// deserialization can extract the payload without depending on user payload field names.
#[derive(Serialize)]
struct CustomDataEnvelope {
    #[serde(rename = "type")]
    type_name: String,
    data_type: serde_json::Value,
    payload: serde_json::Value,
}

impl CustomData {
    fn to_envelope_json_value(&self) -> Result<serde_json::Value, serde_json::Error> {
        let json = self.data.to_json().map_err(|e| {
            serde_json::Error::io(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
        })?;

        let payload: serde_json::Value = serde_json::from_str(&json)?;

        let metadata_value = self.data_type.metadata().map_or(
            serde_json::Value::Object(serde_json::Map::new()),
            |m| {
                serde_json::to_value(m).unwrap_or(serde_json::Value::Object(serde_json::Map::new()))
            },
        );

        let mut data_type_obj = serde_json::Map::new();
        data_type_obj.insert(
            "type_name".to_string(),
            serde_json::Value::String(self.data_type.type_name().to_string()),
        );
        data_type_obj.insert("metadata".to_string(), metadata_value);
        if let Some(id) = self.data_type.identifier() {
            data_type_obj.insert(
                "identifier".to_string(),
                serde_json::Value::String(id.to_string()),
            );
        }

        let envelope = CustomDataEnvelope {
            type_name: self.data.type_name().to_string(),
            data_type: serde_json::Value::Object(data_type_obj),
            payload,
        };

        serde_json::to_value(envelope)
    }
}

impl Serialize for CustomData {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let value = self
            .to_envelope_json_value()
            .map_err(serde::ser::Error::custom)?;
        value.serialize(serializer)
    }
}

pub type JsonDeserializer =
    Box<dyn Fn(serde_json::Value) -> Result<Arc<dyn CustomDataTrait>, anyhow::Error> + Send + Sync>;

fn json_deserializers() -> &'static DashMap<String, JsonDeserializer> {
    static JSON_DESERIALIZERS: std::sync::OnceLock<DashMap<String, JsonDeserializer>> =
        std::sync::OnceLock::new();
    JSON_DESERIALIZERS.get_or_init(DashMap::new)
}

/// Registers a JSON deserializer for the given custom data type name.
/// When `Data::deserialize` sees this type name, it will call this function.
///
/// # Errors
/// Returns an error if the type is already registered.
pub fn register_json_deserializer(
    type_name: &str,
    deserializer: JsonDeserializer,
) -> Result<(), anyhow::Error> {
    match json_deserializers().entry(type_name.to_string()) {
        Entry::Occupied(_) => {
            anyhow::bail!("Custom data type \"{type_name}\" is already registered for JSON");
        }
        Entry::Vacant(v) => {
            v.insert(deserializer);
            Ok(())
        }
    }
}

/// Registers a JSON deserializer for the given custom data type name if not already registered.
/// If the type is already registered, returns `Ok(())` without overwriting (idempotent).
/// Use this where repeated registration can occur (e.g. module init).
///
/// Does not return an error (idempotent insert into `DashMap`).
#[allow(
    clippy::missing_errors_doc,
    reason = "idempotent registration only inserts into a DashMap"
)]
pub fn ensure_json_deserializer_registered(
    type_name: &str,
    deserializer: JsonDeserializer,
) -> Result<(), anyhow::Error> {
    json_deserializers()
        .entry(type_name.to_string())
        .or_insert_with(|| deserializer);
    Ok(())
}

/// Parses a "`data_type`" JSON object into `DataType` (`type_name`, metadata, identifier).
fn parse_data_type_from_value(value: &serde_json::Value) -> anyhow::Result<Option<DataType>> {
    let Some(obj) = value.get("data_type").and_then(|v| v.as_object()) else {
        return Ok(None);
    };

    let Some(type_name) = obj.get("type_name").and_then(|v| v.as_str()) else {
        return Ok(None);
    };

    DataType::from_json_fields(type_name, obj).map(Some)
}

/// Parses the canonical `CustomData` JSON envelope `{ type, data_type, payload }` and returns
/// the payload value to pass to the registered type deserializer. Does not depend on
/// user payload field names.
fn parse_envelope_payload(value: &serde_json::Value) -> Result<serde_json::Value, anyhow::Error> {
    let payload = value
        .get("payload")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("CustomData JSON missing 'payload' field"))?;
    Ok(payload)
}

/// Looks up and runs the JSON deserializer for the given type name.
/// Returns `None` if the type is not registered.
///
/// # Errors
///
/// Returns an error if metadata contains the reserved `identifier` key, the payload is missing,
/// or the deserializer fails.
pub fn deserialize_custom_from_json(
    type_name: &str,
    value: &serde_json::Value,
) -> Result<Option<Data>, anyhow::Error> {
    let deserializer_ref = match json_deserializers().get(type_name) {
        Some(d) => d,
        None => return Ok(None),
    };

    let data_type = parse_data_type_from_value(value)?;
    let payload = parse_envelope_payload(value)?;
    let arc = deserializer_ref.value()(payload)?;
    let custom = match data_type {
        Some(dt) => CustomData::new(arc, dt),
        None => CustomData::from_arc(arc),
    };

    Ok(Some(Data::Custom(custom)))
}

#[cfg(test)]
mod tests {
    use std::{
        hash::{DefaultHasher, Hash, Hasher},
        sync::atomic::{AtomicBool, Ordering},
    };

    use nautilus_core::Params;
    use rstest::rstest;
    use serde::Deserialize;
    use serde_json::json;

    use super::*;
    use crate::{data::HasTsInit, identifiers::InstrumentId};

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    struct TestCustomData {
        ts_init: UnixNanos,
        instrument_id: InstrumentId,
        payload: serde_json::Value,
    }

    impl HasTsInit for TestCustomData {
        fn ts_init(&self) -> UnixNanos {
            self.ts_init
        }
    }

    impl CustomDataTrait for TestCustomData {
        fn type_name(&self) -> &'static str {
            "TestCustomData"
        }

        fn as_any(&self) -> &dyn Any {
            self
        }

        fn ts_event(&self) -> UnixNanos {
            self.ts_init
        }

        fn to_json(&self) -> anyhow::Result<String> {
            Ok(serde_json::to_string(self)?)
        }

        fn clone_arc(&self) -> Arc<dyn CustomDataTrait> {
            Arc::new(self.clone())
        }

        fn eq_arc(&self, other: &dyn CustomDataTrait) -> bool {
            if let Some(other) = other.as_any().downcast_ref::<Self>() {
                self == other
            } else {
                false
            }
        }

        fn type_name_static() -> &'static str {
            "TestCustomData"
        }

        fn from_json(value: serde_json::Value) -> anyhow::Result<Arc<dyn CustomDataTrait>> {
            let parsed: Self = serde_json::from_value(value)?;
            Ok(Arc::new(parsed))
        }
    }

    #[rstest]
    fn test_custom_data_roundtrip(
        #[values(false, true)] msgpack: bool,
        #[values(None, Some(Params::empty()), Some(serde_json::from_value(json!({"key": [1, {"nested": true}]})).unwrap()))]
        metadata: Option<Params>,
        #[values(None, Some("TEST.SIM".to_string()))] identifier: Option<String>,
    ) {
        ensure_custom_data_json_registered::<TestCustomData>()
            .expect("TestCustomData must register for JSON roundtrip test");

        let instrument_id = InstrumentId::from("TEST.SIM");

        let inner = TestCustomData {
            ts_init: UnixNanos::from(100),
            instrument_id,
            payload: json!({"nested": [null, {"min": i64::MIN, "max": u64::MAX, "price": "123.4500"}], "empty": [], "flag": false}),
        };

        let data_type = DataType::new("TestCustomData", metadata, identifier);
        let original = CustomData::new(Arc::new(inner), data_type);
        let roundtripped = if msgpack {
            let bytes = rmp_serde::to_vec_named(&original).unwrap();

            let Data::Custom(value) = rmp_serde::from_slice(&bytes).unwrap() else {
                panic!("custom payload must retain its variant");
            };

            value
        } else {
            let bytes = serde_json::to_vec(&original).unwrap();
            CustomData::from_json_bytes(&bytes).unwrap()
        };

        assert_eq!(
            roundtripped.data_type.type_name(),
            original.data_type.type_name()
        );
        assert_eq!(
            roundtripped.data_type.metadata(),
            original
                .data_type
                .metadata()
                .filter(|value| !value.is_empty())
        );
        assert_eq!(
            roundtripped.data_type.identifier(),
            original.data_type.identifier()
        );
        let orig_inner = original
            .data
            .as_any()
            .downcast_ref::<TestCustomData>()
            .unwrap();
        let rt_inner = roundtripped
            .data
            .as_any()
            .downcast_ref::<TestCustomData>()
            .unwrap();
        assert_eq!(orig_inner, rt_inner);
    }

    #[rstest]
    fn test_custom_data_wrapper() {
        let instrument_id = InstrumentId::from("TEST.SIM");

        let data = TestCustomData {
            ts_init: UnixNanos::from(100),
            instrument_id,
            payload: json!({"value": 42}),
        };

        let data_type = DataType::new("TestCustomData", None, Some(instrument_id.to_string()));
        let custom_data = CustomData::new(Arc::new(data), data_type);

        assert_eq!(custom_data.data.ts_init(), UnixNanos::from(100));
        assert_eq!(Data::Custom(custom_data).instrument_id(), instrument_id);
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    struct TestRegCustomData {
        ts_init: UnixNanos,
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StrictRegCustomData {
        ts_init: UnixNanos,
    }

    impl crate::data::HasTsInit for TestRegCustomData {
        fn ts_init(&self) -> UnixNanos {
            self.ts_init
        }
    }

    impl crate::data::custom::CustomDataTrait for TestRegCustomData {
        fn type_name(&self) -> &'static str {
            "TestRegCustomData"
        }

        fn type_name_static() -> &'static str {
            "TestRegCustomData"
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn ts_event(&self) -> nautilus_core::UnixNanos {
            self.ts_init
        }

        fn to_json(&self) -> anyhow::Result<String> {
            Ok(serde_json::to_string(self)?)
        }

        fn clone_arc(&self) -> Arc<dyn crate::data::CustomDataTrait> {
            Arc::new(self.clone())
        }

        fn eq_arc(&self, other: &dyn crate::data::CustomDataTrait) -> bool {
            other.as_any().downcast_ref::<Self>() == Some(self)
        }

        fn from_json(
            value: serde_json::Value,
        ) -> anyhow::Result<Arc<dyn crate::data::CustomDataTrait>> {
            let t: Self = serde_json::from_value(value)?;
            Ok(Arc::new(t))
        }
    }

    impl crate::data::HasTsInit for StrictRegCustomData {
        fn ts_init(&self) -> UnixNanos {
            self.ts_init
        }
    }

    impl crate::data::custom::CustomDataTrait for StrictRegCustomData {
        fn type_name(&self) -> &'static str {
            "StrictRegCustomData"
        }

        fn type_name_static() -> &'static str {
            "StrictRegCustomData"
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn ts_event(&self) -> nautilus_core::UnixNanos {
            self.ts_init
        }

        fn to_json(&self) -> anyhow::Result<String> {
            Ok(serde_json::to_string(self)?)
        }

        fn clone_arc(&self) -> Arc<dyn crate::data::CustomDataTrait> {
            Arc::new(self.clone())
        }

        fn eq_arc(&self, other: &dyn crate::data::CustomDataTrait) -> bool {
            other.as_any().downcast_ref::<Self>() == Some(self)
        }

        fn from_json(
            value: serde_json::Value,
        ) -> anyhow::Result<Arc<dyn crate::data::CustomDataTrait>> {
            let t: Self = serde_json::from_value(value)?;
            Ok(Arc::new(t))
        }
    }

    #[rstest]
    fn json_registry_roundtrip() {
        let _ = register_custom_data_json::<TestRegCustomData>();

        let data = Data::Custom(CustomData::from_arc(Arc::new(TestRegCustomData {
            ts_init: UnixNanos::from(100),
        })));

        let json = serde_json::to_string(&data).unwrap();
        let back: Data = serde_json::from_str(&json).unwrap();
        match (&data, &back) {
            (Data::Custom(a), Data::Custom(b)) => {
                assert_eq!(a.data.type_name(), b.data.type_name());
                assert_eq!(a.data.ts_init(), b.data.ts_init());
            }
            _ => panic!("expected Custom variant"),
        }
    }

    #[rstest]
    fn json_registry_roundtrip_with_deny_unknown_fields() {
        let _ = register_custom_data_json::<StrictRegCustomData>();

        let data = Data::Custom(CustomData::from_arc(Arc::new(StrictRegCustomData {
            ts_init: UnixNanos::from(200),
        })));

        let json = serde_json::to_string(&data).unwrap();
        let back: Data = serde_json::from_str(&json).unwrap();
        match (&data, &back) {
            (Data::Custom(a), Data::Custom(b)) => {
                assert_eq!(a.data.type_name(), b.data.type_name());
                assert_eq!(a.data.ts_init(), b.data.ts_init());
            }
            _ => panic!("expected Custom variant"),
        }
    }

    #[rstest]
    #[case("ReservedMetadataString", serde_json::json!("shadow"))]
    #[case("ReservedMetadataNull", serde_json::Value::Null)]
    fn json_registry_rejects_reserved_metadata_before_callback(
        #[case] type_name: &str,
        #[case] value: serde_json::Value,
    ) {
        let called = Arc::new(AtomicBool::new(false));
        let called_by_callback = called.clone();
        register_json_deserializer(
            type_name,
            Box::new(move |_| {
                called_by_callback.store(true, Ordering::SeqCst);
                anyhow::bail!("invalid metadata reached callback")
            }),
        )
        .unwrap();

        let custom = CustomData::from_arc(Arc::new(TestRegCustomData {
            ts_init: UnixNanos::from(317),
        }));

        let mut envelope = serde_json::to_value(custom).unwrap();
        envelope["type"] = serde_json::json!(type_name);
        envelope["data_type"]["type_name"] = serde_json::json!(type_name);
        envelope["data_type"]["metadata"]["identifier"] = value;

        let error = deserialize_custom_from_json(type_name, &envelope).unwrap_err();

        assert_eq!(
            error.to_string(),
            "`identifier` is reserved for DataType catalog identity"
        );
        assert!(!called.load(Ordering::SeqCst));
    }

    #[rstest]
    #[case::missing(None)]
    #[case::null(Some(serde_json::Value::Null))]
    #[case::empty(Some(serde_json::json!({})))]
    #[case::populated(Some(serde_json::json!({"source": "feed", "level": 3})))]
    fn json_registry_preserves_envelope_metadata(#[case] metadata: Option<serde_json::Value>) {
        ensure_custom_data_json_registered::<StrictRegCustomData>().unwrap();
        let expected_metadata: Option<Params> = metadata
            .clone()
            .filter(|v| !v.is_null() && v.as_object().is_some_and(|m| !m.is_empty()))
            .map(|v| serde_json::from_value(v).unwrap());

        let data_type = DataType::new(
            "StrictRegCustomData",
            expected_metadata.clone(),
            Some("catalog/317".to_string()),
        );

        let expected = CustomData::new(
            Arc::new(StrictRegCustomData {
                ts_init: UnixNanos::from(317),
            }),
            data_type,
        );

        let mut envelope = serde_json::to_value(&expected).unwrap();
        if let Some(metadata) = metadata {
            envelope["data_type"]["metadata"] = metadata;
        } else {
            envelope["data_type"]
                .as_object_mut()
                .unwrap()
                .remove("metadata");
        }

        let actual = deserialize_custom_from_json("StrictRegCustomData", &envelope)
            .unwrap()
            .unwrap();

        let Data::Custom(actual) = actual else {
            panic!("expected Custom variant");
        };

        assert_eq!(
            serde_json::to_value(&actual).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
        assert_eq!(actual.data_type.metadata(), expected_metadata.as_ref());
        assert_eq!(actual.data_type.identifier(), Some("catalog/317"));
    }

    #[rstest]
    #[case::missing(None)]
    #[case::null(Some(serde_json::Value::Null))]
    #[case::missing_type_name(Some(serde_json::json!({"metadata": {"source": "feed"}})))]
    fn json_registry_preserves_missing_descriptor_fallback(
        #[case] descriptor: Option<serde_json::Value>,
    ) {
        ensure_custom_data_json_registered::<StrictRegCustomData>().unwrap();

        let expected = CustomData::from_arc(Arc::new(StrictRegCustomData {
            ts_init: UnixNanos::from(317),
        }));

        let mut envelope = serde_json::to_value(&expected).unwrap();
        if let Some(descriptor) = descriptor {
            envelope["data_type"] = descriptor;
        } else {
            envelope.as_object_mut().unwrap().remove("data_type");
        }

        let actual = deserialize_custom_from_json("StrictRegCustomData", &envelope)
            .unwrap()
            .unwrap();

        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
    }

    #[rstest]
    fn data_type_registry_result_hashes_like_equal_values_from_all_routes() {
        fn hash_data_type(data_type: &DataType) -> u64 {
            let mut hasher = DefaultHasher::new();
            data_type.hash(&mut hasher);
            hasher.finish()
        }

        let metadata = serde_json::json!({"key": "value"});

        let constructed = DataType::new(
            "ExampleType",
            Some(serde_json::from_value(metadata.clone()).unwrap()),
            Some("catalog/path".to_string()),
        );

        let persistence_json = serde_json::json!({
            "type_name": constructed.type_name(),
            "metadata": metadata,
            "identifier": constructed.identifier(),
        });
        let persisted = DataType::from_persistence_json(&persistence_json.to_string()).unwrap();
        let registry_envelope = serde_json::json!({"data_type": persistence_json});
        let registered = parse_data_type_from_value(&registry_envelope)
            .unwrap()
            .unwrap();
        let deserialization_payload = serde_json::json!({
            "type_name": constructed.type_name(),
            "metadata": constructed.metadata(),
            "topic": constructed.topic(),
            "hash": constructed.precomputed_hash() ^ u64::MAX,
            "identifier": constructed.identifier(),
        });
        let deserialized: DataType = serde_json::from_value(deserialization_payload).unwrap();

        // Eq and Hash both observe `topic` alone, so they cannot detect a route that drops or
        // rewrites the other fields. Assert those explicitly as well, or a registry regression
        // that lost `identifier` would still satisfy this test.
        for data_type in [&deserialized, &persisted, &registered] {
            assert_eq!(data_type, &constructed);
            assert_eq!(hash_data_type(data_type), hash_data_type(&constructed));
            assert_eq!(data_type.type_name(), constructed.type_name());
            assert_eq!(data_type.metadata(), constructed.metadata());
            assert_eq!(data_type.identifier(), constructed.identifier());
            assert_eq!(data_type.topic(), constructed.topic());
        }
    }

    #[rstest]
    fn ensure_json_deserializer_registered_is_idempotent() {
        let deserializer: JsonDeserializer = Box::new(|value| {
            let t: TestRegCustomData = serde_json::from_value(value)?;
            Ok(Arc::new(t) as Arc<dyn crate::data::CustomDataTrait>)
        });

        let r1 = ensure_json_deserializer_registered("IdempotentTestJson", deserializer);
        assert!(r1.is_ok(), "first registration should succeed");

        let deserializer2: JsonDeserializer = Box::new(|value| {
            let t: TestRegCustomData = serde_json::from_value(value)?;
            Ok(Arc::new(t) as Arc<dyn crate::data::CustomDataTrait>)
        });

        let r2 = ensure_json_deserializer_registered("IdempotentTestJson", deserializer2);
        assert!(
            r2.is_ok(),
            "second registration with same type_name should succeed (idempotent)"
        );
    }

    #[rstest]
    fn register_json_deserializer_fails_on_duplicate() {
        let deserializer: JsonDeserializer = Box::new(|value| {
            let t: TestRegCustomData = serde_json::from_value(value)?;
            Ok(Arc::new(t) as Arc<dyn crate::data::CustomDataTrait>)
        });

        let r1 = register_json_deserializer("StrictDuplicateTestJson", deserializer);
        assert!(r1.is_ok());

        let deserializer2: JsonDeserializer = Box::new(|value| {
            let t: TestRegCustomData = serde_json::from_value(value)?;
            Ok(Arc::new(t) as Arc<dyn crate::data::CustomDataTrait>)
        });

        let r2 = register_json_deserializer("StrictDuplicateTestJson", deserializer2);
        assert!(r2.is_err());
        let err_msg = r2.unwrap_err().to_string();
        assert!(
            err_msg.contains("already registered"),
            "expected 'already registered' in error, found: {err_msg}"
        );
    }

    #[rstest]
    #[case::metadata_only(None, "META.SIM")]
    #[case::identifier_first(Some("IDENT.SIM"), "IDENT.SIM")]
    fn test_custom_data_instrument_id_source(
        #[case] identifier: Option<&str>,
        #[case] expected: &str,
    ) {
        let metadata = serde_json::from_value(json!({"instrument_id": "META.SIM"})).unwrap();

        let data = TestCustomData {
            ts_init: UnixNanos::from(100),
            instrument_id: InstrumentId::from("TEST.SIM"),
            payload: json!({}),
        };

        let data_type = DataType::new(
            "TestCustomData",
            Some(metadata),
            identifier.map(String::from),
        );

        let custom = Data::Custom(CustomData::new(Arc::new(data), data_type));

        assert_eq!(custom.instrument_id(), InstrumentId::from(expected));
    }

    #[rstest]
    fn test_from_json_bytes_rejects_built_in_data() {
        let bytes = serde_json::to_vec(&Data::Quote(crate::data::QuoteTick::default())).unwrap();

        let error = CustomData::from_json_bytes(&bytes).unwrap_err();

        assert_eq!(error.to_string(), "JSON does not represent CustomData");
    }
}
