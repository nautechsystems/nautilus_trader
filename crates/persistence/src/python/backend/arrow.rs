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

//! Arrow IPC conversion for Python catalog bindings.

use std::{io::Cursor, sync::Arc};

use arrow::{
    array::new_null_array, datatypes::Schema, ipc::reader::StreamReader, record_batch::RecordBatch,
};
use nautilus_model::data::{NautilusDataType, NautilusRecordType};
use nautilus_serialization::arrow::catalog_display::{catalog_display_schema, catalog_raw_schema};
use pyo3::{exceptions::PyIOError, prelude::*};

use super::to_pyio_err;
use crate::common::arrow::{catalog_record_schema, ensure_catalog_record_schema_decodes};

pub(crate) fn arrow_ipc_data_schema(
    data_type: &NautilusDataType,
    batches: &[RecordBatch],
    display: bool,
) -> PyResult<Schema> {
    arrow_ipc_schema(
        batches,
        |_| false,
        || {
            if display {
                catalog_display_schema(data_type).map_err(to_pyio_err)
            } else {
                catalog_raw_schema(data_type).map_err(to_pyio_err)
            }
        },
    )
}

pub(crate) fn arrow_ipc_record_schema(
    record_type: NautilusRecordType,
    batches: &[RecordBatch],
) -> PyResult<Schema> {
    arrow_ipc_schema(
        batches,
        |schema| ensure_catalog_record_schema_decodes(record_type, schema).is_ok(),
        || catalog_record_schema(record_type).map_err(to_pyio_err),
    )
}

// Files written before optional columns were appended hold a leading prefix of the widest schema.
// `arrow_ipc_batches` fills the columns that they lack with nulls, so `accepts_prefix` must confirm
// that those columns are optional.
fn arrow_ipc_schema(
    batches: &[RecordBatch],
    accepts_prefix: impl Fn(&Schema) -> bool,
    empty_schema: impl FnOnce() -> PyResult<Schema>,
) -> PyResult<Schema> {
    match batches.iter().max_by_key(|batch| batch.num_columns()) {
        Some(widest) => {
            let fields = widest.schema().fields().clone();

            if batches.iter().any(|batch| {
                let schema = batch.schema();
                let (present, missing) = fields.split_at(batch.num_columns());
                schema.fields()[..] != *present || !(missing.is_empty() || accepts_prefix(&schema))
            }) {
                return Err(PyIOError::new_err(
                    "Arrow IPC result batches do not share one physical schema",
                ));
            }

            let metadata = widest.schema().metadata().clone();

            if batches
                .iter()
                .any(|batch| batch.schema().metadata() != &metadata)
            {
                Ok(Schema::new(fields))
            } else {
                Ok(widest.schema().as_ref().clone())
            }
        }
        None => empty_schema(),
    }
}

pub(crate) fn arrow_ipc_batches(
    schema: &Schema,
    batches: Vec<RecordBatch>,
) -> PyResult<Vec<RecordBatch>> {
    let schema = Arc::new(schema.clone());
    batches
        .into_iter()
        .map(|batch| {
            if batch.schema().as_ref() == schema.as_ref() {
                Ok(batch)
            } else {
                let mut columns = batch.columns().to_vec();
                columns.extend(
                    schema.fields()[columns.len()..]
                        .iter()
                        .map(|field| new_null_array(field.data_type(), batch.num_rows())),
                );
                RecordBatch::try_new(Arc::clone(&schema), columns).map_err(to_pyio_err)
            }
        })
        .collect()
}

pub(crate) fn arrow_record_batches_from_pybytes(data: Vec<u8>) -> PyResult<Vec<RecordBatch>> {
    let cursor = Cursor::new(data);
    let reader = StreamReader::try_new(cursor, None)
        .map_err(|e| PyIOError::new_err(format!("Failed to decode Arrow IPC bytes: {e}")))?;
    reader
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| PyIOError::new_err(format!("Failed to decode Arrow IPC bytes: {e}")))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    const SCHEMA_ERROR: &str = "OSError: Arrow IPC result batches do not share one physical schema";

    #[rstest]
    #[case::gap_before_present_column(NautilusRecordType::OrderCanceled, &["causation_id"])]
    #[case::one_of_two_optional_columns(NautilusRecordType::FillReport, &["is_settlement"])]
    #[case::column_the_decoder_requires(
        NautilusRecordType::FillReport,
        &["venue_position_id", "avg_px", "is_settlement"]
    )]
    fn test_arrow_ipc_record_schema_rejects_incompatible_batches(
        #[case] record_type: NautilusRecordType,
        #[case] omitted: &[&str],
    ) {
        Python::initialize();
        let batches =
            batches_with_and_without(catalog_record_schema(record_type).unwrap(), omitted);

        let error = arrow_ipc_record_schema(record_type, &batches).unwrap_err();

        assert_eq!(error.to_string(), SCHEMA_ERROR);
    }

    #[rstest]
    fn test_arrow_ipc_data_schema_rejects_missing_nullable_column() {
        Python::initialize();
        let data_type = NautilusDataType::InstrumentStatus;
        let batches =
            batches_with_and_without(catalog_raw_schema(&data_type).unwrap(), &["identifier"]);

        let error = arrow_ipc_data_schema(&data_type, &batches, false).unwrap_err();

        assert_eq!(error.to_string(), SCHEMA_ERROR);
    }

    fn batches_with_and_without(schema: Schema, omitted: &[&str]) -> [RecordBatch; 2] {
        let present: Vec<_> = (0..schema.fields().len())
            .filter(|&index| !omitted.contains(&schema.field(index).name().as_str()))
            .collect();
        assert_eq!(present.len() + omitted.len(), schema.fields().len());
        let batch = RecordBatch::new_empty(Arc::new(schema));

        [batch.project(&present).unwrap(), batch]
    }
}
