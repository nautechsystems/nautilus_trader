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

//! Arrow schemas and codecs for custom data, registered by type name.

use std::sync::{Arc, OnceLock};

use ::arrow::{
    datatypes::{DataType as ArrowDataType, Field, Schema},
    record_batch::RecordBatch,
};
use dashmap::{DashMap, mapref::entry::Entry};

use crate::data::{CustomDataTrait, Data};

pub type ArrowEncoder =
    Box<dyn Fn(&[Arc<dyn CustomDataTrait>]) -> Result<RecordBatch, anyhow::Error> + Send + Sync>;
pub type ArrowDecoder = Box<
    dyn Fn(
            &std::collections::HashMap<String, String>,
            RecordBatch,
        ) -> Result<Vec<Data>, anyhow::Error>
        + Send
        + Sync,
>;

/// Registers Arrow schema, encoder, and decoder for the given custom data type name.
///
/// # Errors
/// Returns an error if the type is already registered for Arrow.
pub fn register_arrow(
    type_name: &str,
    schema: Arc<Schema>,
    encoder: ArrowEncoder,
    decoder: ArrowDecoder,
) -> Result<(), anyhow::Error> {
    match registry().entry(type_name.to_string()) {
        Entry::Occupied(_) => {
            anyhow::bail!("Custom data type \"{type_name}\" is already registered for Arrow");
        }
        Entry::Vacant(v) => {
            v.insert((schema, encoder, decoder));
            Ok(())
        }
    }
}

/// Registers Arrow schema, encoder, and decoder for the given custom data type name if not already
/// registered. If the type is already registered, returns `Ok(())` without overwriting (idempotent).
/// Use this where repeated registration can occur (e.g. module init).
///
/// Does not return an error (idempotent insert into `DashMap`).
#[allow(
    clippy::missing_errors_doc,
    reason = "idempotent registration only inserts into a DashMap"
)]
pub fn ensure_arrow_registered(
    type_name: &str,
    schema: Arc<Schema>,
    encoder: ArrowEncoder,
    decoder: ArrowDecoder,
) -> Result<(), anyhow::Error> {
    registry()
        .entry(type_name.to_string())
        .or_insert_with(|| (schema, encoder, decoder));
    Ok(())
}

/// Returns the Arrow schema for the given custom type name, if registered.
#[must_use]
pub fn get_arrow_schema(type_name: &str) -> Option<Arc<Schema>> {
    registry()
        .get(type_name)
        .map(|entry| Arc::clone(&entry.value().0))
}

/// Encodes a slice of custom data trait objects to a `RecordBatch` using the registered encoder.
///
/// # Errors
/// Returns an error if the type is not registered or encoding fails.
pub fn encode_custom_to_arrow(
    type_name: &str,
    items: &[Arc<dyn CustomDataTrait>],
) -> Result<Option<RecordBatch>, anyhow::Error> {
    let entry = match registry().get(type_name) {
        Some(e) => e,
        None => return Ok(None),
    };

    let encoder = &entry.value().1;
    encoder(items).map(Some)
}

/// Decodes a `RecordBatch` into `Vec<Data>` using the registered decoder.
///
/// # Errors
/// Returns an error if the type is not registered or decoding fails.
#[expect(
    clippy::implicit_hasher,
    reason = "callers always use the default hasher"
)]
pub fn decode_custom_from_arrow(
    type_name: &str,
    metadata: &std::collections::HashMap<String, String>,
    record_batch: RecordBatch,
) -> Result<Option<Vec<Data>>, anyhow::Error> {
    let entry = match registry().get(type_name) {
        Some(e) => e,
        None => return Ok(None),
    };

    let decoder = &entry.value().2;
    decoder(metadata, record_batch).map(Some)
}

/// Validates that a custom Arrow write schema contains no unsupported opaque byte fields.
///
/// `allow_binary` is reserved for the Rust macro's documented `Vec<u8>` exemption. Python
/// schemas cannot prove that provenance and must pass `false`.
///
/// # Errors
///
/// Returns an error if an unsupported opaque byte field is found. The error names the first such
/// field.
pub fn validate_custom_arrow_schema(
    type_name: &str,
    schema: &Schema,
    allow_binary: bool,
) -> anyhow::Result<()> {
    for field in schema.fields() {
        validate_custom_arrow_field(type_name, field, allow_binary)?;
    }

    Ok(())
}

fn validate_custom_arrow_field(
    type_name: &str,
    field: &Field,
    allow_binary: bool,
) -> anyhow::Result<()> {
    match field.data_type() {
        ArrowDataType::Binary if allow_binary => Ok(()),
        ArrowDataType::Binary
        | ArrowDataType::LargeBinary
        | ArrowDataType::BinaryView
        | ArrowDataType::FixedSizeBinary(_) => anyhow::bail!(
            "custom write schema `{type_name}` contains opaque byte field `{}`: {}",
            field.name(),
            field.data_type(),
        ),
        ArrowDataType::List(child)
        | ArrowDataType::LargeList(child)
        | ArrowDataType::ListView(child)
        | ArrowDataType::LargeListView(child)
        | ArrowDataType::FixedSizeList(child, _)
        | ArrowDataType::Map(child, _) => {
            validate_custom_arrow_field(type_name, child, allow_binary)
        }
        ArrowDataType::Struct(children) => {
            for child in children {
                validate_custom_arrow_field(type_name, child, allow_binary)?;
            }

            Ok(())
        }
        ArrowDataType::Dictionary(_, value) => {
            let child = Field::new(field.name(), value.as_ref().clone(), field.is_nullable());
            validate_custom_arrow_field(type_name, &child, allow_binary)
        }
        _ => Ok(()),
    }
}

type Registry = DashMap<String, (Arc<Schema>, ArrowEncoder, ArrowDecoder)>;

fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(DashMap::new)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn ensure_arrow_registered_is_idempotent() {
        let schema = Arc::new(Schema::empty());

        let encoder: ArrowEncoder =
            Box::new(|_| Ok(RecordBatch::new_empty(Arc::new(Schema::empty()))));

        let decoder: ArrowDecoder = Box::new(|_, _| Ok(Vec::new()));

        let r1 = ensure_arrow_registered("IdempotentTestArrow", schema, encoder, decoder);
        assert!(r1.is_ok(), "first Arrow registration should succeed");

        let schema2 = Arc::new(Schema::empty());

        let encoder2: ArrowEncoder =
            Box::new(|_| Ok(RecordBatch::new_empty(Arc::new(Schema::empty()))));

        let decoder2: ArrowDecoder = Box::new(|_, _| Ok(Vec::new()));

        let r2 = ensure_arrow_registered("IdempotentTestArrow", schema2, encoder2, decoder2);
        assert!(
            r2.is_ok(),
            "second Arrow registration with same type_name should be idempotent"
        );
    }

    #[rstest]
    fn python_custom_arrow_schema_rejects_opaque_bytes() {
        let schema = Schema::new(vec![Field::new("payload", ArrowDataType::Binary, false)]);

        let error = validate_custom_arrow_schema("PythonPayload", &schema, false).unwrap_err();

        assert_eq!(
            error.to_string(),
            "custom write schema `PythonPayload` contains opaque byte field `payload`: Binary",
        );
    }
}
