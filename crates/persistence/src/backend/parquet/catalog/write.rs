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

//! Parquet catalog write paths.

#![expect(
    clippy::missing_errors_doc,
    reason = "catalog write functions validate catalog-controlled batches and forward storage errors"
)]

use std::sync::Arc;

use arrow::datatypes::SchemaRef;
use nautilus_serialization::arrow::catalog_identifier_from_metadata;
use object_store::PutMode;

use super::{
    BTreeMap, CustomData, Data, DataBatch, EncodeToRecordBatch, HasCatalogDataType, HasTsInit,
    Instrument, InstrumentAny, NautilusDataType, NautilusRecordType, ObjectPath, ObjectStoreExt,
    Params, ParquetDataCatalog, PathBuf, RecordBatch, Serialize, UnixNanos,
    WRITE_SKIP_DISJOINT_CHECK, are_intervals_disjoint, group_custom_data_by_type,
    instrument_any_type, instrument_path_prefix, local_to_object_store_path,
    parquet_data_path_prefix, prepare_custom_data_batch, record_batch_without_identifier_column,
    record_path_prefix, timestamps_to_filename, to_snake_case, write_catalog_batch,
};
use crate::{
    backend::parquet::{
        intervals::check_new_intervals_disjoint,
        io::{encode_parquet_batches, stored_record_schema},
        paths::catalog_filename,
    },
    common::{
        metadata::record_batch_ts_init_range,
        storage::{MAX_CATALOG_ARRAY_BYTES, MAX_CATALOG_DATA_BYTES},
    },
    errors::CatalogOverlapError,
};

impl ParquetDataCatalog {
    /// Writes mixed data types to the catalog by separating them into type-specific collections.
    ///
    /// This method takes a heterogeneous collection of market data and separates it by type,
    /// then writes each type to its appropriate location in the catalog. This is useful when
    /// processing mixed data streams or bulk data imports.
    ///
    /// # Parameters
    ///
    /// - `data`: A vector of mixed [`Data`] enum variants.
    /// - `start`: Optional start timestamp to override the data's natural range.
    /// - `end`: Optional end timestamp to override the data's natural range.
    ///
    /// # Notes
    ///
    /// - Data is automatically sorted by type before writing.
    /// - Each data type is written to its own directory structure.
    /// - Instrument definitions use their own `ts_init` range.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use nautilus_model::data::Data;
    /// use nautilus_persistence::backend::parquet::catalog::ParquetDataCatalog;
    ///
    /// let mut catalog = ParquetDataCatalog::builder()
    ///     .uri("/tmp/nautilus_data")
    ///     .build()?;
    /// let mixed_data: Vec<Data> = vec![/* mixed data types */];
    ///
    /// catalog.write_data_enum(&mixed_data, None, None, None)?;
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    pub fn write_data_enum(
        &self,
        data: &[Data],
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
        skip_disjoint_check: Option<bool>,
    ) -> anyhow::Result<()> {
        let mut batches = Vec::new();
        let mut custom = Vec::new();

        for batch in DataBatch::from_data_vec_grouped(data)? {
            match batch {
                DataBatch::Custom(data) => custom.extend(data.iter().cloned()),
                batch => batches.push(batch),
            }
        }

        // Check every custom group of every type name before any file is written
        let custom_writes =
            self.prepare_custom_data_groups(&custom, start, end, skip_disjoint_check)?;

        for batch in &batches {
            write_catalog_batch(self, batch, start, end, skip_disjoint_check)?;
        }

        for write in &custom_writes {
            self.write_custom_data_prepared(write, skip_disjoint_check)?;
        }

        Ok(())
    }

    pub(super) fn write_grouped_to_parquet<T>(
        &self,
        data: &[T],
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
        skip_disjoint_check: Option<bool>,
    ) -> anyhow::Result<()>
    where
        T: Clone + HasTsInit + EncodeToRecordBatch + HasCatalogDataType,
    {
        let mut groups: BTreeMap<Option<String>, Vec<T>> = BTreeMap::new();

        for item in data {
            let identifier = catalog_identifier_from_metadata(&item.metadata());
            groups.entry(identifier).or_default().push(item.clone());
        }

        for items in groups.into_values() {
            self.write_to_parquet(&items, start, end, skip_disjoint_check)?;
        }

        Ok(())
    }

    /// Writes Arrow batches into catalog under a record type optional identifier.
    ///
    /// Stores top-level `Utf8View` columns as `Utf8` to match typed record writes. If the target
    /// file already holds the same rows, returns without writing.
    ///
    /// # Errors
    ///
    /// Returns an error if batches do not contain `ts_init` or cannot be persisted, if the target
    /// file exists with different rows, or if the interval overlaps another file (unless skipped).
    pub fn write_record_batches(
        &mut self,
        record_type: &NautilusRecordType,
        identifier: Option<&str>,
        batches: &[RecordBatch],
        params: &Params,
    ) -> anyhow::Result<()> {
        if batches.is_empty() || batches.iter().all(|batch| batch.num_rows() == 0) {
            return Ok(());
        }

        let (start_ts, end_ts) = record_batch_ts_init_range(batches)?;
        let record_prefix = record_path_prefix(record_type);
        let directory = self.make_path(record_prefix.as_ref(), identifier)?;
        self.write_parquet_file_checked_with_schema(
            &directory,
            UnixNanos::from(start_ts),
            UnixNanos::from(end_ts),
            batches,
            Some(&Arc::new(stored_record_schema(batches[0].schema_ref()))),
            params.get_bool(WRITE_SKIP_DISJOINT_CHECK).unwrap_or(false),
            "File",
            None,
            None,
        )?;
        Ok(())
    }

    /// Writes typed data to a Parquet file in the catalog.
    ///
    /// This is the core method for persisting market data to the catalog. It handles data
    /// validation, batching, compression, and ensures proper file organization with
    /// timestamp-based naming.
    ///
    /// # Type Parameters
    ///
    /// - `T`: The data type to write, must implement required traits for serialization and cataloging.
    ///
    /// # Parameters
    ///
    /// - `data`: Vector of data records to write (must be in ascending timestamp order).
    /// - `start`: Optional start timestamp to override the natural data range.
    /// - `end`: Optional end timestamp to override the natural data range.
    ///
    /// # Returns
    ///
    /// Returns the [`PathBuf`] of the created file, or an empty path if no data was provided.
    /// If the target file already holds the same rows, returns the path without writing.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Data serialization to Arrow record batches fails.
    /// - Object store write operations fail.
    /// - File path construction fails.
    /// - The target file exists with different rows.
    /// - Writing would create non-disjoint timestamp intervals.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - Data timestamps are not in ascending order.
    /// - Record batches are empty after conversion.
    /// - Required metadata is missing from the schema.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use nautilus_model::data::QuoteTick;
    /// use nautilus_persistence::backend::parquet::catalog::ParquetDataCatalog;
    ///
    /// let mut catalog = ParquetDataCatalog::builder()
    ///     .uri("/tmp/nautilus_data")
    ///     .build()?;
    /// let quotes: Vec<QuoteTick> = vec![/* quote data */];
    ///
    /// let path = catalog.write_to_parquet(&quotes, None, None, None)?;
    /// println!("Data written to: {:?}", path);
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    pub fn write_to_parquet<T>(
        &self,
        data: &[T],
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
        skip_disjoint_check: Option<bool>,
    ) -> anyhow::Result<PathBuf>
    where
        T: HasTsInit + EncodeToRecordBatch + HasCatalogDataType,
    {
        let (Some(first), Some(last)) = (data.first(), data.last()) else {
            return Ok(PathBuf::new());
        };

        let type_name = to_snake_case(std::any::type_name::<T>());
        Self::check_ascending_timestamps(data, &type_name)?;
        Self::check_chunk_identity(data, &type_name)?;

        let start_ts = start.unwrap_or(first.ts_init());
        let end_ts = end.unwrap_or(last.ts_init());

        let batches = self.data_to_record_batches(data)?;
        let schema = batches.first().expect("Batches are empty.").schema();

        let data_type = T::catalog_data_type();
        let path_prefix = parquet_data_path_prefix(&data_type);

        let identifier = if matches!(data_type, NautilusDataType::Bar) {
            schema.metadata.get("bar_type").cloned()
        } else {
            schema.metadata.get("instrument_id").cloned()
        };

        let directory = self.make_path(path_prefix.as_ref(), identifier.as_deref())?;
        self.write_parquet_file_checked(
            &directory,
            start_ts,
            end_ts,
            &batches,
            skip_disjoint_check.unwrap_or(false),
            "File",
            Some(&format!("{type_name} data")),
            None,
        )
    }

    /// Writes custom data to a Parquet file in the catalog.
    ///
    /// This method handles writing custom data types that implement `CustomDataTrait`.
    /// Custom data is organized by type name in a `custom/{type_name}/` directory structure.
    ///
    /// # Parameters
    ///
    /// - `data`: Vector of custom data items to write (must be in ascending timestamp order).
    /// - `start`: Optional start timestamp to override the natural data range.
    /// - `end`: Optional end timestamp to override the natural data range.
    /// - `skip_disjoint_check`: Whether to skip interval disjointness validation.
    ///
    /// # Returns
    ///
    /// Returns the [`PathBuf`] of the created file, or an empty path if no data was provided.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The registered Arrow schema omits `ts_init` or uses incompatible timestamp types.
    /// - Data serialization to Arrow record batches fails.
    /// - Object store write operations fail.
    /// - File path construction fails.
    /// - The target file exists with different rows.
    /// - Writing would create non-disjoint timestamp intervals (unless skipped).
    pub fn write_custom_data_batch<D>(
        &self,
        data: D,
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
        skip_disjoint_check: Option<bool>,
    ) -> anyhow::Result<PathBuf>
    where
        D: AsRef<[CustomData]>,
    {
        let data = data.as_ref().iter().collect::<Vec<_>>();
        self.write_custom_data_refs_batch(&data, start, end, skip_disjoint_check)
    }

    fn write_custom_data_refs_batch(
        &self,
        data: &[&CustomData],
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
        skip_disjoint_check: Option<bool>,
    ) -> anyhow::Result<PathBuf> {
        if data.is_empty() {
            return Ok(PathBuf::new());
        }

        let write = self.prepare_custom_data_write(data, start, end)?;
        self.write_custom_data_prepared(&write, skip_disjoint_check)
    }

    /// Writes custom data as one file per [`DataType`](nautilus_model::data::DataType) group.
    ///
    /// Every group is prepared and checked before any file is written, so a call whose groups
    /// would share a file, or overlap within a directory while the disjoint check is active,
    /// fails without writing anything.
    pub(crate) fn write_custom_data_groups(
        &self,
        data: &[CustomData],
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
        skip_disjoint_check: Option<bool>,
    ) -> anyhow::Result<()> {
        for write in &self.prepare_custom_data_groups(data, start, end, skip_disjoint_check)? {
            self.write_custom_data_prepared(write, skip_disjoint_check)?;
        }

        Ok(())
    }

    // Prepares one write per custom data group and rejects groups that would share a file or,
    // while the disjoint check is active, overlap within a directory. A file holds one data type,
    // so two such groups cannot be stored together, and writing them in turn would skip the
    // second as an existing file.
    pub(crate) fn prepare_custom_data_groups(
        &self,
        data: &[CustomData],
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
        skip_disjoint_check: Option<bool>,
    ) -> anyhow::Result<Vec<CustomDataWrite>> {
        let check_disjoint = !skip_disjoint_check.unwrap_or(false);
        let mut writes = Vec::new();
        let mut directory_intervals: BTreeMap<String, Vec<(u64, u64)>> = BTreeMap::new();

        for group in group_custom_data_by_type(data) {
            let write = self.prepare_custom_data_write(&group, start, end)?;
            let interval = (write.start_ts.as_u64(), write.end_ts.as_u64());
            let intervals = directory_intervals
                .entry(write.directory.clone())
                .or_default();

            anyhow::ensure!(
                !intervals.contains(&interval),
                "Cannot write custom data for {} with different metadata to the same file {}: \
                 a file holds one data type",
                write.type_name,
                PathBuf::from(&write.directory)
                    .join(catalog_filename(write.start_ts, write.end_ts, None))
                    .display(),
            );
            intervals.push(interval);
            anyhow::ensure!(
                !check_disjoint || are_intervals_disjoint(intervals),
                "Cannot write custom data for {} with different metadata over overlapping \
                 intervals {intervals:?} in {}",
                write.type_name,
                write.directory,
            );

            writes.push(write);
        }

        Ok(writes)
    }

    pub(crate) fn prepare_custom_data_write(
        &self,
        data: &[&CustomData],
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
    ) -> anyhow::Result<CustomDataWrite> {
        let (batch, type_name, identifier, start_ts, end_ts) = prepare_custom_data_batch(data)?;
        let directory = self.make_path_custom_data(&type_name, identifier.as_deref())?;

        Ok(CustomDataWrite {
            type_name,
            directory,
            start_ts: start.unwrap_or(start_ts),
            end_ts: end.unwrap_or(end_ts),
            batches: vec![record_batch_without_identifier_column(batch)?],
        })
    }

    pub(crate) fn write_custom_data_prepared(
        &self,
        write: &CustomDataWrite,
        skip_disjoint_check: Option<bool>,
    ) -> anyhow::Result<PathBuf> {
        self.write_parquet_file_checked(
            &write.directory,
            write.start_ts,
            write.end_ts,
            &write.batches,
            skip_disjoint_check.unwrap_or(false),
            "File",
            None,
            None,
        )
    }

    /// Writes instruments to Parquet files in the catalog.
    ///
    /// Instruments are stored under their instrument ID directory using timestamp-ranged
    /// file names, allowing multiple historical versions of the same instrument to be
    /// appended over time:
    /// `data/instruments/{instrument_id}/{start_ts}-{end_ts}.parquet`
    ///
    /// # Parameters
    ///
    /// - `instruments`: Vector of instruments to write.
    ///
    /// # Returns
    ///
    /// Returns a vector of paths to the created files.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Data serialization fails.
    /// - Object store write operations fail.
    /// - File path construction fails.
    /// - A target file exists with different rows.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use nautilus_model::instruments::InstrumentAny;
    /// use nautilus_persistence::backend::parquet::catalog::ParquetDataCatalog;
    ///
    /// let mut catalog = ParquetDataCatalog::builder()
    ///     .uri("/tmp/nautilus_data")
    ///     .build()?;
    /// let instruments: Vec<InstrumentAny> = vec![/* instruments */];
    ///
    /// let paths = catalog.write_instruments(instruments)?;
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    pub fn write_instruments(
        &self,
        instruments: Vec<InstrumentAny>,
    ) -> anyhow::Result<Vec<PathBuf>> {
        if instruments.is_empty() {
            return Ok(Vec::new());
        }

        // Group instruments by concrete type and instrument_id so mixed InstrumentAny
        // inputs are written as separate parquet batches with stable ordering.
        let mut by_type_and_id: BTreeMap<(String, String), Vec<InstrumentAny>> = BTreeMap::new();

        for instrument in instruments {
            let instrument_type = instrument_any_type(&instrument);
            let instrument_prefix = instrument_path_prefix(&instrument_type).to_string();
            let instrument_id = Instrument::id(&instrument).to_string();
            by_type_and_id
                .entry((instrument_prefix, instrument_id))
                .or_default()
                .push(instrument);
        }

        let mut paths = Vec::new();

        for ((instrument_prefix, instrument_id), instrument_group) in by_type_and_id {
            Self::check_ascending_timestamps(&instrument_group, "instrument")?;

            let (Some(first), Some(last)) = (instrument_group.first(), instrument_group.last())
            else {
                continue;
            };

            let start_ts = HasTsInit::ts_init(first);
            let end_ts = HasTsInit::ts_init(last);
            let batches = self.data_to_record_batches(&instrument_group)?;

            let directory = self.make_path(&instrument_prefix, Some(instrument_id.as_str()))?;

            // ArrowWriter stores the full schema (including `type_name` metadata) in ARROW:schema.
            // When reading, use the builder's schema for metadata (see query_instruments).
            let path = self.write_parquet_file_checked(
                &directory,
                start_ts,
                end_ts,
                &batches,
                false,
                "Instrument file",
                Some(&format!("instrument data for {instrument_id}")),
                None,
            )?;

            paths.push(path);
        }

        Ok(paths)
    }

    /// Writes `batches` to a timestamp-named parquet file in `directory`, validating interval
    /// disjointness unless `skip_disjoint_check`. A file which already exists with these rows is
    /// left as it is, and one with different rows is an overlap error.
    ///
    /// `file_label` and `data_description` parameterize the log messages so callers keep their
    /// site-specific wording (`data_description = None` suppresses the pre-write log).
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn write_parquet_file_checked(
        &self,
        directory: &str,
        start_ts: UnixNanos,
        end_ts: UnixNanos,
        batches: &[RecordBatch],
        skip_disjoint_check: bool,
        file_label: &str,
        data_description: Option<&str>,
        replay_identity: Option<&str>,
    ) -> anyhow::Result<PathBuf> {
        self.write_parquet_file_checked_with_schema(
            directory,
            start_ts,
            end_ts,
            batches,
            None,
            skip_disjoint_check,
            file_label,
            data_description,
            replay_identity,
        )
    }

    // As `write_parquet_file_checked`, storing the file under `schema` when set
    #[expect(clippy::too_many_arguments)]
    fn write_parquet_file_checked_with_schema(
        &self,
        directory: &str,
        start_ts: UnixNanos,
        end_ts: UnixNanos,
        batches: &[RecordBatch],
        schema: Option<&SchemaRef>,
        skip_disjoint_check: bool,
        file_label: &str,
        data_description: Option<&str>,
        replay_identity: Option<&str>,
    ) -> anyhow::Result<PathBuf> {
        self.recover_consolidation(&self.to_object_path(directory)?)?;
        let filename = catalog_filename(start_ts, end_ts, replay_identity);

        let path = PathBuf::from(directory).join(&filename);
        let object_path = self.to_object_path(&path.to_string_lossy())?;

        // A replay identity names the file after the staged source of its rows
        let keep_existing = || -> anyhow::Result<PathBuf> {
            if replay_identity.is_some()
                || self.file_matches_rows(
                    &object_path,
                    batches,
                    schema,
                    MAX_CATALOG_DATA_BYTES,
                    MAX_CATALOG_ARRAY_BYTES,
                )?
            {
                log::info!(
                    "{file_label} {} already exists, skipping write",
                    path.display()
                );
                return Ok(path.clone());
            }
            Err(CatalogOverlapError(format!(
                "Writing file {filename} with interval ({start_ts}, {end_ts}) would create \
                 non-disjoint intervals: the file exists with different rows"
            ))
            .into())
        };

        if self.file_exists(&path.to_string_lossy())? {
            return keep_existing();
        }

        if !skip_disjoint_check {
            let current_intervals = self.get_directory_intervals(directory)?;
            check_new_intervals_disjoint(
                &current_intervals,
                &[(start_ts.as_u64(), end_ts.as_u64())],
                || {
                    format!(
                        "Writing file {filename} with interval ({start_ts}, {end_ts}) would \
                         create non-disjoint intervals. Existing intervals: {current_intervals:?}"
                    )
                },
            )?;
        }

        if let Some(data_description) = data_description {
            log::info!(
                "Writing {} batches of {data_description} to {}",
                batches.len(),
                path.display(),
            );
        }

        let upload = |mode: PutMode| {
            self.execute_async(|| self.put_parquet_file(batches, schema, &object_path, mode))
        };

        // Create-only, so that of two processes which write one interval, the second compares rows
        let Err(e) = upload(PutMode::Create) else {
            return Ok(path);
        };

        let create_error = e.downcast_ref::<object_store::Error>();

        if matches!(
            create_error,
            Some(object_store::Error::AlreadyExists { .. })
        ) {
            return keep_existing();
        }

        // Stores without a create-only write, and a local filesystem without hard links, which
        // fails one with a platform error, keep the replacing write
        let replace = replay_identity.is_none()
            && (create_error.is_some_and(is_create_unsupported)
                || !self.is_remote_uri() && !self.file_exists(&path.to_string_lossy())?);

        if !replace {
            return Err(e);
        }

        upload(PutMode::Overwrite)?;

        Ok(path)
    }

    // Writes under `schema` when set, or else under the schema of the first batch
    async fn put_parquet_file(
        &self,
        batches: &[RecordBatch],
        schema: Option<&SchemaRef>,
        path: &ObjectPath,
        mode: PutMode,
    ) -> anyhow::Result<()> {
        let buffer = encode_parquet_batches(
            batches,
            schema.cloned(),
            path,
            Some(self.compression),
            Some(self.max_row_group_size),
            None,
            None,
        )?;
        self.object_store
            .put_opts(path, buffer.into(), mode.into())
            .await?;
        Ok(())
    }

    /// Writes typed data to a JSON file in the catalog.
    ///
    /// This method provides an alternative to Parquet format for data export and debugging.
    /// JSON files are human-readable but less efficient for large datasets.
    ///
    /// # Type Parameters
    ///
    /// - `T`: The data type to write, must implement serialization and cataloging traits.
    ///
    /// # Parameters
    ///
    /// - `data`: Vector of data records to write (must be in ascending timestamp order).
    /// - `path`: Optional custom directory path (defaults to catalog's standard structure).
    /// - `write_metadata`: Whether to write a separate metadata file alongside the data.
    ///
    /// # Returns
    ///
    /// Returns the [`PathBuf`] of the created JSON file.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - JSON serialization fails.
    /// - Object store write operations fail.
    /// - File path construction fails.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use std::path::PathBuf;
    /// use nautilus_model::data::TradeTick;
    /// use nautilus_persistence::backend::parquet::catalog::ParquetDataCatalog;
    ///
    /// let mut catalog = ParquetDataCatalog::builder()
    ///     .uri("/tmp/nautilus_data")
    ///     .build()?;
    /// let trades: Vec<TradeTick> = vec![/* trade data */];
    ///
    /// let path = catalog.write_to_json(
    ///     trades,
    ///     Some(PathBuf::from("/custom/path")),
    ///     true  // write metadata
    /// )?;
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    pub fn write_to_json<T>(
        &self,
        data: Vec<T>,
        path: Option<PathBuf>,
        write_metadata: bool,
    ) -> anyhow::Result<PathBuf>
    where
        T: HasTsInit + Serialize + HasCatalogDataType + EncodeToRecordBatch,
    {
        let (Some(first), Some(last)) = (data.first(), data.last()) else {
            return Ok(PathBuf::new());
        };

        let type_name = to_snake_case(std::any::type_name::<T>());
        Self::check_ascending_timestamps(&data, &type_name)?;

        let start_ts = first.ts_init();
        let end_ts = last.ts_init();

        let data_type = T::catalog_data_type();
        let path_prefix = parquet_data_path_prefix(&data_type);

        let directory = match path {
            Some(path) => path,
            None => PathBuf::from(self.make_path(path_prefix.as_ref(), None)?),
        };

        let filename = timestamps_to_filename(start_ts, end_ts).replace(".parquet", ".json");
        let json_path = directory.join(&filename);

        log::info!(
            "Writing {} records of {type_name} data to {}",
            data.len(),
            json_path.display(),
        );

        if write_metadata {
            let metadata = T::chunk_metadata(&data);
            let metadata_path = json_path.with_extension("metadata.json");
            log::info!("Writing metadata to {}", metadata_path.display());

            // Use object store for metadata file
            let metadata_object_path = ObjectPath::from(local_to_object_store_path(&metadata_path));
            let metadata_json = serde_json::to_vec_pretty(&metadata)?;
            self.execute_async(|| async {
                let _: object_store::PutResult = self
                    .object_store
                    .put(&metadata_object_path, metadata_json.into())
                    .await?;
                Ok(())
            })?;
        }

        // Use object store for main JSON file
        let json_object_path = ObjectPath::from(local_to_object_store_path(&json_path));
        let json_data = serde_json::to_vec_pretty(&serde_json::to_value(data)?)?;
        self.execute_async(|| async {
            let _: object_store::PutResult = self
                .object_store
                .put(&json_object_path, json_data.into())
                .await?;
            Ok(())
        })?;

        Ok(json_path)
    }

    /// Validates that data timestamps are in ascending order.
    ///
    /// # Parameters
    ///
    /// - `data`: Slice of data records to validate.
    /// - `type_name`: Name of the data type for error messages.
    pub fn check_ascending_timestamps<T: HasTsInit>(
        data: &[T],
        type_name: &str,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            data.array_windows()
                .all(|[a, b]| a.ts_init() <= b.ts_init()),
            "{type_name} timestamps must be in ascending order"
        );
        Ok(())
    }

    // Rejects data whose elements carry different chunk metadata, such as two instruments or
    // precisions, since one file stores one identity.
    pub(crate) fn check_chunk_identity<T: EncodeToRecordBatch>(
        data: &[T],
        type_name: &str,
    ) -> anyhow::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let chunk_metadata = T::chunk_metadata(data);

        if let Some(position) = data
            .iter()
            .position(|item| !item.matches_chunk_metadata(&chunk_metadata))
        {
            anyhow::bail!(
                "Cannot write {type_name} data with mixed identities: element {position} has \
                 metadata {:?} but the chunk has {chunk_metadata:?}; write each \
                 instrument or bar type separately",
                data[position].metadata(),
            );
        }

        Ok(())
    }

    /// Converts data into Arrow record batches for Parquet serialization.
    ///
    /// This method chunks the data according to the configured batch size and converts
    /// each chunk into an Arrow record batch with appropriate metadata.
    ///
    /// # Type Parameters
    ///
    /// - `T`: The data type to convert, must implement required encoding traits.
    ///
    /// # Parameters
    ///
    /// - `data`: Vector of data records to convert.
    ///
    /// # Returns
    ///
    /// Returns a vector of Arrow [`RecordBatch`] instances ready for Parquet serialization.
    ///
    /// # Errors
    ///
    /// Returns an error if record batch encoding fails for any chunk.
    pub fn data_to_record_batches<T>(&self, data: &[T]) -> anyhow::Result<Vec<RecordBatch>>
    where
        T: HasTsInit + EncodeToRecordBatch,
    {
        if data.is_empty() {
            return Ok(Vec::new());
        }

        let mut batches = Vec::new();
        let metadata = EncodeToRecordBatch::chunk_metadata(data);

        for chunk in data.chunks(self.batch_size) {
            let record_batch = T::encode_batch(&metadata, chunk)?;
            let record_batch = record_batch_without_identifier_column(record_batch)?;
            batches.push(record_batch);
        }

        Ok(batches)
    }
}

// A custom data group prepared for writing, with its target directory and file range.
pub(crate) struct CustomDataWrite {
    type_name: String,
    directory: String,
    start_ts: UnixNanos,
    end_ts: UnixNanos,
    pub(crate) batches: Vec<RecordBatch>,
}

impl CustomDataWrite {
    pub(crate) fn path(&self) -> PathBuf {
        let filename = catalog_filename(self.start_ts, self.end_ts, None);
        PathBuf::from(&self.directory).join(filename)
    }
}

// HTTP stores report `NotImplemented`. Some S3-compatible stores answer `If-None-Match` with a
// 501, which `object_store` reports as a generic error
fn is_create_unsupported(error: &object_store::Error) -> bool {
    match error {
        object_store::Error::NotImplemented { .. } => true,
        #[cfg(feature = "cloud")]
        object_store::Error::Generic { source, .. } => source
            .downcast_ref::<object_store::RetryError>()
            .and_then(object_store::RetryError::status)
            .is_some_and(|status| status.as_u16() == 501),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        fmt::Display,
        fs::File,
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
    };
    #[cfg(feature = "cloud")]
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::{SocketAddr, TcpListener, TcpStream},
        thread::JoinHandle,
    };

    #[cfg(feature = "cloud")]
    use ahash::AHashMap;
    use arrow::{
        array::{ArrayRef, Int64Array, StringArray, StringViewArray, UInt64Array},
        datatypes::{DataType, Field, Schema},
        record_batch::RecordBatch,
    };
    use futures::{StreamExt, TryStreamExt, stream::BoxStream};
    use nautilus_core::{Params, UnixNanos};
    use nautilus_model::{
        data::{
            NautilusDataType, NautilusRecordType, OrderBookDelta, OrderBookDepth, QuoteTick,
            stubs::{stub_delta, stub_depth10},
        },
        identifiers::InstrumentId,
        types::{Price, Quantity},
    };
    use nautilus_serialization::arrow::{
        DecodeFromRecordBatch, KEY_IDENTIFIER, KEY_PRICE_PRECISION, KEY_SIZE_PRECISION,
        json_string_field, timestamp_array, timestamp_data_type,
    };
    use object_store::{
        CopyOptions, GetOptions, GetRange, GetResult, ListResult, MultipartUpload, ObjectMeta,
        ObjectStore, ObjectStoreExt, PutMode, PutMultipartOptions, PutOptions, PutPayload,
        PutResult, Result as ObjectStoreResult, memory::InMemory, path::Path as ObjectPath,
    };
    use parquet::{
        arrow::{ArrowWriter, arrow_reader::ParquetRecordBatchReaderBuilder},
        basic::{Compression, ZstdLevel},
    };
    use rstest::rstest;
    use tempfile::TempDir;

    use super::ParquetDataCatalog;
    use crate::{
        backend::parquet::{io::read_parquet_from_object_store, paths::catalog_filename},
        common::{
            datafusion::DataBackendSession,
            storage::{CatalogReadError, MAX_CATALOG_DATA_BYTES, tests::RecordingStore},
        },
        errors::CatalogOverlapError,
    };

    #[rstest]
    fn depth_write_shares_file_metadata_across_chunks(stub_depth10: OrderBookDepth) {
        let mut empty = stub_depth10.clone();
        empty.bids.clear();
        empty.asks.clear();
        empty.bid_counts.clear();
        empty.ask_counts.clear();
        let directory = TempDir::new().unwrap();
        let catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .batch_size(2)
            .max_row_group_size(2)
            .build()
            .unwrap();
        let data = vec![empty.clone(), empty, stub_depth10];

        let path = catalog.write_to_parquet(&data, None, None, None).unwrap();
        let builder = ParquetRecordBatchReaderBuilder::try_new(
            File::open(directory.path().join(path)).unwrap(),
        )
        .unwrap();
        let metadata = HashMap::from(builder.schema().metadata());
        let batches = builder
            .build()
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let decoded = batches
            .iter()
            .cloned()
            .flat_map(|batch| OrderBookDepth::decode_batch(&metadata, batch).unwrap())
            .collect::<Vec<_>>();

        assert_eq!(metadata[KEY_PRICE_PRECISION], "2");
        assert_eq!(metadata[KEY_SIZE_PRECISION], "0");
        assert_eq!(decoded.len(), 3);
        assert_eq!(decoded, data);
        assert_eq!(decoded[2].bids[0].price.precision, 2);
    }

    #[rstest]
    fn leading_clear_delta_writes_with_following_precision(stub_delta: OrderBookDelta) {
        let directory = TempDir::new().unwrap();
        let catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .batch_size(2)
            .build()
            .unwrap();
        let clear = OrderBookDelta::clear(
            stub_delta.instrument_id,
            0,
            UnixNanos::from(1),
            UnixNanos::from(1),
        );
        let second_clear = OrderBookDelta::clear(
            stub_delta.instrument_id,
            0,
            UnixNanos::from(2),
            UnixNanos::from(2),
        );

        let path = catalog
            .write_to_parquet(&[clear, second_clear, stub_delta], None, None, None)
            .unwrap();
        let builder = ParquetRecordBatchReaderBuilder::try_new(
            File::open(directory.path().join(&path)).unwrap(),
        )
        .unwrap();
        let metadata = HashMap::from(builder.schema().metadata());
        let decoded = builder
            .build()
            .unwrap()
            .map(|batch| OrderBookDelta::decode_batch(&metadata, batch.unwrap()).unwrap())
            .collect::<Vec<_>>()
            .concat();

        assert!(directory.path().join(path).exists());
        assert_eq!(metadata[KEY_PRICE_PRECISION], "2");
        assert_eq!(decoded[2].order.price.precision, 2);
    }

    #[derive(Debug, Default)]
    struct CreateRaceStore {
        inner: InMemory,
        create_calls: AtomicUsize,
        already_exists: bool,
        fail_head: AtomicBool,
        // The file that another process stores between the existence check and this write
        winner: Option<Vec<u8>>,
        create_unsupported: bool,
        // Reported for HEAD and ranged reads, as if the stored bytes ended a file of this size
        reported_size: Option<u64>,
    }

    impl Display for CreateRaceStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("create-race")
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for CreateRaceStore {
        async fn put_opts(
            &self,
            location: &ObjectPath,
            payload: PutPayload,
            opts: PutOptions,
        ) -> ObjectStoreResult<PutResult> {
            if let Some(winner) = &self.winner {
                self.inner.put(location, winner.clone().into()).await?;
            }

            if opts.mode == PutMode::Create {
                self.create_calls.fetch_add(1, Ordering::Relaxed);

                if self.create_unsupported {
                    return Err(object_store::Error::NotImplemented {
                        operation: "create-only `put_opts`".into(),
                        implementer: self.to_string(),
                    });
                }

                if !self.already_exists {
                    return Err(object_store::Error::Generic {
                        store: "create-race",
                        source: "injected create failure".into(),
                    });
                }

                return Err(object_store::Error::AlreadyExists {
                    path: location.to_string(),
                    source: Box::new(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "injected create race",
                    )),
                });
            }

            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &ObjectPath,
            opts: PutMultipartOptions,
        ) -> ObjectStoreResult<Box<dyn MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_opts(
            &self,
            location: &ObjectPath,
            mut options: GetOptions,
        ) -> ObjectStoreResult<GetResult> {
            if options.head && self.fail_head.load(Ordering::Relaxed) {
                return Err(object_store::Error::Generic {
                    store: "create-race",
                    source: "injected head failure".into(),
                });
            }

            let Some(size) = self.reported_size else {
                return self.inner.get_opts(location, options).await;
            };
            let head = options.head;
            let range = match &options.range {
                Some(GetRange::Bounded(range)) => Some(range.clone()),
                _ => None,
            };

            if let Some(range) = &range {
                let shift = size - self.inner.head(location).await?.size;
                options.range = Some(GetRange::Bounded(range.start - shift..range.end - shift));
            }
            let mut result = self.inner.get_opts(location, options).await?;

            if head || range.is_some() {
                result.meta.size = size;
            }

            if let Some(range) = range {
                result.range = range;
            }
            Ok(result)
        }

        fn list(
            &self,
            prefix: Option<&ObjectPath>,
        ) -> BoxStream<'static, ObjectStoreResult<ObjectMeta>> {
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&ObjectPath>,
        ) -> ObjectStoreResult<ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        fn delete_stream(
            &self,
            locations: BoxStream<'static, ObjectStoreResult<ObjectPath>>,
        ) -> BoxStream<'static, ObjectStoreResult<ObjectPath>> {
            self.inner.delete_stream(locations)
        }

        async fn copy_opts(
            &self,
            from: &ObjectPath,
            to: &ObjectPath,
            opts: CopyOptions,
        ) -> ObjectStoreResult<()> {
            self.inner.copy_opts(from, to, opts).await
        }
    }

    // Writes one file of `rows` and returns its path
    fn write_rows_file(catalog: &ParquetDataCatalog, rows: &[RecordBatch]) -> PathBuf {
        catalog
            .write_parquet_file_checked(
                "data/custom/rows",
                UnixNanos::from(1),
                UnixNanos::from(2),
                rows,
                false,
                "Rows file",
                None,
                None,
            )
            .unwrap()
    }

    fn rows_of(columns: Vec<(&str, ArrayRef)>) -> Vec<RecordBatch> {
        vec![RecordBatch::try_from_iter(columns).unwrap()]
    }

    fn timestamps(count: usize) -> ArrayRef {
        Arc::new(UInt64Array::from_iter_values(0..count as u64))
    }

    fn texts(count: usize, length: usize) -> ArrayRef {
        Arc::new(StringArray::from_iter_values(
            (0..count).map(|i| format!("{i:0>length$}")),
        ))
    }

    fn text_views(count: usize, length: usize) -> ArrayRef {
        Arc::new(StringViewArray::from_iter_values(
            (0..count).map(|i| format!("{i:0>length$}")),
        ))
    }

    // Damage a row group so decoding past the limit fails.
    #[rstest]
    #[case::stored_bytes(Compression::UNCOMPRESSED, 1)]
    #[case::decoded_bytes(Compression::ZSTD(ZstdLevel::default()), 1)]
    #[case::before_first_decode(Compression::ZSTD(ZstdLevel::default()), 0)]
    fn stored_rows_far_larger_than_the_incoming_ones_are_not_read(
        #[case] compression: Compression,
        #[case] damaged_group: usize,
    ) {
        let directory = TempDir::new().unwrap();
        let catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .compression(compression)
            .max_row_group_size(2_000)
            .build()
            .unwrap();
        let stored = rows_of(vec![
            ("ts_init", timestamps(3_000)),
            ("value", texts(3_000, 4_096)),
        ]);
        let incoming = rows_of(vec![
            ("ts_init", timestamps(3_000)),
            ("value", texts(3_000, 4)),
        ]);
        let path = directory.path().join(write_rows_file(&catalog, &stored));
        let mut bytes = std::fs::read(&path).unwrap();
        let (start, length) = ParquetRecordBatchReaderBuilder::try_new(File::open(&path).unwrap())
            .unwrap()
            .metadata()
            .row_group(damaged_group)
            .column(1)
            .byte_range();
        let start = usize::try_from(start).unwrap();
        bytes[start..start + usize::try_from(length).unwrap()].fill(0xff);
        std::fs::write(&path, bytes).unwrap();
        let object_path = catalog.to_object_path(&path.to_string_lossy()).unwrap();

        let matches = catalog.file_matches_rows(&object_path, &incoming, None, 65_536, 65_536);
        let unbounded =
            catalog.file_matches_rows(&object_path, &incoming, None, u64::MAX, usize::MAX);
        let other_type = rows_of(vec![
            ("ts_init", timestamps(3_000)),
            ("value", timestamps(3_000)),
        ]);
        let mismatch =
            catalog.file_matches_rows(&object_path, &other_type, None, u64::MAX, usize::MAX);

        assert!(!matches.unwrap());
        assert!(!mismatch.unwrap());
        assert!(unbounded.is_err());
    }

    #[rstest]
    #[case::added(None, Some((KEY_IDENTIFIER, texts(2, 4))))]
    #[case::removed(Some((KEY_IDENTIFIER, texts(2, 4))), None)]
    #[case::changed_type(Some((KEY_IDENTIFIER, timestamps(2))), Some((KEY_IDENTIFIER, texts(2, 4))))]
    #[case::duplicate_name(Some(("value", texts(2, 4))), Some(("value", texts(2, 5))))]
    fn record_retry_rejects_changed_columns(
        #[case] stored: Option<(&str, ArrayRef)>,
        #[case] incoming: Option<(&str, ArrayRef)>,
    ) {
        let directory = TempDir::new().unwrap();
        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();
        let mut write = |extra: Option<(&str, ArrayRef)>| {
            let mut columns = vec![
                (
                    "ts_init",
                    Arc::new(timestamp_array([1, 2]).unwrap()) as ArrayRef,
                ),
                ("value", texts(2, 3)),
            ];
            columns.extend(extra);
            catalog.write_record_batches(
                &NautilusRecordType::AccountState,
                Some("AUD/USD.SIM"),
                &rows_of(columns),
                &Params::default(),
            )
        };
        write(stored).unwrap();

        let error = write(incoming).unwrap_err();

        assert!(error.is::<CatalogOverlapError>(), "{error:#}");
    }

    #[rstest]
    #[case::second_batch_adds_identifier(false)]
    #[case::plain_text_becomes_json(true)]
    fn record_retry_checks_batch_fields(#[case] json: bool) {
        let directory = TempDir::new().unwrap();
        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();
        let stored = rows_of(vec![
            ("ts_init", Arc::new(timestamp_array([1, 2]).unwrap())),
            (
                "payload",
                Arc::new(StringArray::from(vec![r#""first""#, r#"{"a":1}"#])),
            ),
        ]);
        let mut write = |rows: &[RecordBatch]| {
            catalog.write_record_batches(
                &NautilusRecordType::AccountState,
                None,
                rows,
                &Params::default(),
            )
        };
        write(&stored).unwrap();
        let incoming = if json {
            let schema = Schema::new(vec![
                Field::new("ts_init", timestamp_data_type(), false),
                json_string_field("payload", false),
            ]);
            vec![
                RecordBatch::try_new(
                    Arc::new(schema),
                    vec![
                        stored[0].column(0).clone(),
                        Arc::new(StringArray::from(vec![r#""first""#, r#"{ "a": 1 }"#])),
                    ],
                )
                .unwrap(),
            ]
        } else {
            let mut batches = vec![stored[0].slice(0, 1)];
            batches.extend(rows_of(vec![
                ("ts_init", Arc::new(timestamp_array([2]).unwrap())),
                ("payload", Arc::new(StringArray::from(vec![r#"{"a":1}"#]))),
                (KEY_IDENTIFIER, Arc::new(StringArray::from(vec!["other"]))),
            ]));
            batches
        };

        let error = write(&incoming).unwrap_err();

        assert!(error.is::<CatalogOverlapError>(), "{error:#}");
    }

    #[rstest]
    fn record_retry_ignores_empty_trailing_batch_fields() {
        let directory = TempDir::new().unwrap();
        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();
        let mut rows = rows_of(vec![
            ("ts_init", Arc::new(timestamp_array([1, 2]).unwrap())),
            ("value", texts(2, 3)),
        ]);
        rows.push(RecordBatch::new_empty(Arc::new(Schema::new(vec![
            Field::new("ts_init", timestamp_data_type(), false),
            Field::new(KEY_IDENTIFIER, DataType::Utf8, false),
        ]))));
        let mut write = || {
            catalog.write_record_batches(
                &NautilusRecordType::AccountState,
                None,
                &rows,
                &Params::default(),
            )
        };
        write().unwrap();

        write().unwrap();
    }

    #[rstest]
    fn record_retry_checks_identity_from_empty_first_batch() {
        let directory = TempDir::new().unwrap();
        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();
        let rows = rows_of(vec![(
            "ts_init",
            Arc::new(timestamp_array([1, 2]).unwrap()),
        )]);
        let mut write = |rows: &[RecordBatch]| {
            catalog.write_record_batches(
                &NautilusRecordType::AccountState,
                None,
                rows,
                &Params::default(),
            )
        };
        write(&rows).unwrap();
        let schema = Schema::new_with_metadata(
            rows[0].schema().fields().clone(),
            HashMap::from([("instrument_id".to_string(), "AUD/USD.SIM".to_string())]),
        );
        let empty = RecordBatch::new_empty(Arc::new(schema));

        let error = write(&[empty, rows[0].clone()]).unwrap_err();

        assert!(error.is::<CatalogOverlapError>(), "{error:#}");
    }

    // The floors of one byte leave the limits to the incoming rows alone
    #[rstest]
    #[case::text(
        rows_of(vec![("ts_init", timestamps(3_000)), ("value", texts(3_000, 200))]),
        None
    )]
    #[case::text_views_in_large_row_groups(
        rows_of(vec![("value", text_views(50_000, 60))]),
        None
    )]
    #[case::identifier_in_the_file_only(
        rows_of(vec![("ts_init", timestamps(3_000))]),
        Some("ETHUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL")
    )]
    fn equal_rows_above_the_floors_match(
        #[case] incoming: Vec<RecordBatch>,
        #[case] stored_identifier: Option<&str>,
        #[values(Compression::UNCOMPRESSED, Compression::ZSTD(ZstdLevel::default()))]
        compression: Compression,
    ) {
        let directory = TempDir::new().unwrap();
        let catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .compression(compression)
            .max_row_group_size(100_000)
            .build()
            .unwrap();
        let stored = match stored_identifier {
            Some(identifier) => {
                let count = incoming[0].num_rows();
                let identifiers = StringArray::from_iter_values(vec![identifier; count]);
                let mut columns: Vec<(String, ArrayRef)> = incoming[0]
                    .schema()
                    .fields()
                    .iter()
                    .map(|field| field.name().clone())
                    .zip(incoming[0].columns().iter().cloned())
                    .collect();
                columns.push((KEY_IDENTIFIER.to_string(), Arc::new(identifiers)));
                vec![RecordBatch::try_from_iter(columns).unwrap()]
            }
            None => incoming.clone(),
        };
        let path = directory.path().join(write_rows_file(&catalog, &stored));
        let object_path = catalog.to_object_path(&path.to_string_lossy()).unwrap();

        let matches = catalog.file_matches_rows(&object_path, &incoming, None, 1, 1);

        assert!(matches.unwrap());
    }

    #[rstest]
    fn promotion_writes_to_memory_store_without_copy_support() {
        let catalog = ParquetDataCatalog {
            base_path: "catalog".to_string(),
            original_uri: "memory://".to_string(),
            object_store: Arc::new(InMemory::new()),
            session: DataBackendSession::new(5_000),
            batch_size: 5_000,
            compression: parquet::basic::Compression::SNAPPY,
            max_row_group_size: 5_000,
        };

        let batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                "ts_init",
                DataType::Int64,
                false,
            )])),
            vec![Arc::new(Int64Array::from(vec![1]))],
        )
        .unwrap();

        let path = catalog
            .write_parquet_file_checked(
                "quotes/TEST",
                UnixNanos::from(1),
                UnixNanos::from(1),
                &[batch],
                false,
                "Promoted file",
                None,
                Some("memory-replay"),
            )
            .unwrap();
        let object_path = catalog.to_object_path(&path.to_string_lossy()).unwrap();
        catalog
            .execute_async(|| async {
                catalog.object_store.head(&object_path).await?;
                Ok(())
            })
            .unwrap();
    }

    #[rstest]
    fn promotion_accepts_already_exists_after_head_miss() {
        let object_store = Arc::new(CreateRaceStore {
            inner: InMemory::new(),
            create_calls: AtomicUsize::new(0),
            already_exists: true,
            fail_head: AtomicBool::new(false),
            ..Default::default()
        });

        let catalog = ParquetDataCatalog {
            base_path: "catalog".to_string(),
            original_uri: "memory://".to_string(),
            object_store: object_store.clone(),
            session: DataBackendSession::new(5_000),
            batch_size: 5_000,
            compression: parquet::basic::Compression::SNAPPY,
            max_row_group_size: 5_000,
        };

        let batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                "ts_init",
                DataType::Int64,
                false,
            )])),
            vec![Arc::new(Int64Array::from(vec![1]))],
        )
        .unwrap();

        catalog
            .write_parquet_file_checked(
                "quotes/TEST",
                UnixNanos::from(1),
                UnixNanos::from(1),
                &[batch],
                true,
                "Promoted file",
                None,
                Some("racing-replay"),
            )
            .unwrap();

        assert_eq!(object_store.create_calls.load(Ordering::Relaxed), 1);
    }

    #[rstest]
    #[case::same_rows(1, true)]
    #[case::other_rows(2, false)]
    fn write_compares_the_file_that_another_process_stored_first(
        #[case] winner_ts: i64,
        #[case] accepted: bool,
    ) {
        let winner = ts_init_batch(winner_ts);
        let mut bytes = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut bytes, winner.schema(), None).unwrap();
        writer.write(&winner).unwrap();
        writer.close().unwrap();
        let catalog = race_catalog(CreateRaceStore {
            already_exists: true,
            winner: Some(bytes),
            ..Default::default()
        });

        let result = write_first_interval(&catalog, 1, None);
        let stored = stored_ts_inits(&catalog);

        match result {
            Ok(_) => assert!(accepted),
            Err(e) => {
                assert!(!accepted, "{e:#}");
                assert!(e.is::<CatalogOverlapError>(), "{e:#}");
            }
        }
        assert_eq!(stored, [winner_ts]);
    }

    #[rstest]
    #[case::http_store("https://host/catalog", true)]
    #[case::local_filesystem_without_hard_links("/catalog", false)]
    fn write_replaces_on_a_store_without_create_only_writes(
        #[case] uri: &str,
        #[case] create_unsupported: bool,
    ) {
        let mut catalog = race_catalog(CreateRaceStore {
            create_unsupported,
            ..Default::default()
        });
        catalog.original_uri = uri.to_string();

        write_first_interval(&catalog, 1, None).unwrap();

        assert_eq!(stored_ts_inits(&catalog), [1]);
    }

    #[rstest]
    fn write_propagates_a_create_error_from_a_remote_store() {
        let mut catalog = race_catalog(CreateRaceStore::default());
        catalog.original_uri = "s3://bucket/catalog".to_string();

        let error = write_first_interval(&catalog, 1, None).unwrap_err();
        let files = catalog.list_parquet_files("quotes/TEST").unwrap();

        assert!(
            format!("{error:#}").contains("injected create failure"),
            "unexpected error: {error:#}"
        );
        assert!(files.is_empty(), "{files:?}");
    }

    // One row does not fill a file past the read limit, so such a file holds other rows
    #[rstest]
    fn write_reads_a_stored_file_past_the_read_limit_as_other_rows() {
        let catalog = race_catalog(CreateRaceStore {
            create_unsupported: true,
            reported_size: Some(MAX_CATALOG_DATA_BYTES + 1),
            ..Default::default()
        });
        let filename = catalog_filename(UnixNanos::from(1), UnixNanos::from(1), None);
        let path = catalog
            .to_object_path(&format!("quotes/TEST/{filename}"))
            .unwrap();
        write_first_interval(&catalog, 1, None).unwrap();

        let error = write_first_interval(&catalog, 1, None).unwrap_err();
        let limited_read = catalog.execute_async(|| async {
            read_parquet_from_object_store(catalog.object_store.clone(), &path).await
        });

        assert!(error.is::<CatalogOverlapError>(), "{error:#}");
        assert!(matches!(
            limited_read.unwrap_err().downcast_ref(),
            Some(CatalogReadError::Size { .. })
        ));
    }

    #[rstest]
    #[case::other_row_count(&[1, 1], 0)]
    #[case::same_row_count(&[2], 1)]
    fn write_downloads_a_stored_file_only_when_its_row_count_matches(
        #[case] written: &[i64],
        #[case] expected_downloads: usize,
    ) {
        let object_store = Arc::new(RecordingStore::default());
        let mut catalog = race_catalog(CreateRaceStore::default());
        catalog.base_path = String::new();
        catalog.object_store = object_store.clone();
        let path = write_first_interval(&catalog, 1, None).unwrap();
        let path = catalog.to_object_path(&path.to_string_lossy()).unwrap();
        let earlier_reads = object_store.reads().len();
        let batch = RecordBatch::try_new(
            ts_init_batch(1).schema(),
            vec![Arc::new(Int64Array::from(written.to_vec()))],
        )
        .unwrap();

        let error = catalog
            .write_parquet_file_checked(
                "quotes/TEST",
                UnixNanos::from(1),
                UnixNanos::from(1),
                &[batch],
                false,
                "File",
                None,
                None,
            )
            .unwrap_err();
        let downloads = object_store.reads()[earlier_reads..]
            .iter()
            .filter(|(location, head, range)| *location == path && !head && range.is_none())
            .count();

        assert!(error.is::<CatalogOverlapError>(), "{error:#}");
        assert_eq!(downloads, expected_downloads);
    }

    #[cfg(feature = "cloud")]
    #[rstest]
    #[case::not_implemented("501 Not Implemented", true, &[true, false])]
    #[case::bad_request("400 Bad Request", false, &[true])]
    fn write_replaces_when_an_s3_store_answers_a_create_with_501(
        #[case] create_status: &'static str,
        #[case] accepted: bool,
        #[case] expected_create_only: &[bool],
        #[values(false, true)] record_write: bool,
    ) {
        let (address, server) = serve_s3(create_status);
        let options = AHashMap::from([
            ("aws_endpoint".to_string(), format!("http://{address}")),
            ("aws_allow_http".to_string(), "true".to_string()),
            ("aws_access_key_id".to_string(), "TESTKEYID".to_string()),
            (
                "aws_secret_access_key".to_string(),
                "test-secret".to_string(),
            ),
        ]);
        let mut catalog = ParquetDataCatalog::builder()
            .uri("s3://test-bucket/catalog")
            .storage_options(options)
            .build()
            .unwrap();

        let result = if record_write {
            let schema = Schema::new(vec![
                Field::new("ts_init", timestamp_data_type(), false),
                Field::new("name", DataType::Utf8View, false),
            ]);
            let batch = RecordBatch::try_new(
                Arc::new(schema),
                vec![
                    Arc::new(timestamp_array([1]).unwrap()),
                    Arc::new(StringViewArray::from(vec!["a"])),
                ],
            )
            .unwrap();
            catalog.write_record_batches(
                &NautilusRecordType::AccountState,
                Some("AUD/USD.SIM"),
                &[batch],
                &Params::default(),
            )
        } else {
            let quote = QuoteTick::new(
                InstrumentId::from("ETH/USDT.BINANCE"),
                Price::from("1.0001"),
                Price::from("1.0002"),
                Quantity::from("100"),
                Quantity::from("100"),
                UnixNanos::from(1),
                UnixNanos::from(1),
            );
            catalog
                .write_to_parquet(&[quote], None, None, None)
                .map(|_| ())
        };
        drop(TcpStream::connect(address).unwrap());
        let puts = server.join().unwrap();
        let create_only = puts.iter().map(|put| put.0).collect::<Vec<_>>();

        match result {
            Ok(()) => assert!(accepted),
            Err(e) => {
                assert!(!accepted, "{e:#}");
                assert!(format!("{e:#}").contains(create_status), "{e:#}");
            }
        }
        assert_eq!(create_only, expected_create_only);

        if record_write {
            for (_, body) in puts {
                let stored = Arc::new(InMemory::new());
                let path = ObjectPath::from("put.parquet");
                let (_, schema) = catalog
                    .execute_async(|| async {
                        stored.put(&path, body.into()).await?;
                        read_parquet_from_object_store(stored.clone(), &path).await
                    })
                    .unwrap();
                assert_eq!(
                    schema.field_with_name("name").unwrap().data_type(),
                    &DataType::Utf8
                );
            }
        }
    }

    #[cfg(feature = "cloud")]
    type S3Puts = Vec<(bool, Vec<u8>)>;

    // Serves an empty S3 bucket which answers a create-only PUT with `create_status` and any other
    // PUT with success. An empty connection stops the server.
    #[cfg(feature = "cloud")]
    fn serve_s3(create_status: &'static str) -> (SocketAddr, JoinHandle<S3Puts>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let mut puts = Vec::new();

            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();

                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();

                    if line.trim_end().is_empty() {
                        break;
                    }
                    head.push_str(&line.to_ascii_lowercase());
                }

                if head.is_empty() {
                    break;
                }
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .map_or(0, |length| length.parse().unwrap());
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();

                let (status, content) = if head.starts_with("put ") {
                    let create_only = head.contains("\r\nif-none-match: *");
                    puts.push((create_only, body));
                    let status = if create_only { create_status } else { "200 OK" };
                    (status, "")
                } else if head.contains("list-type=2") {
                    ("200 OK", "<ListBucketResult></ListBucketResult>")
                } else {
                    ("404 Not Found", "")
                };
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\netag: \"1\"\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{content}",
                    content.len(),
                )
                .unwrap();
            }
            puts
        });
        (address, server)
    }

    #[rstest]
    fn replay_write_keeps_the_existing_file() {
        let directory = TempDir::new().unwrap();
        let catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();
        let path = write_first_interval(&catalog, 1, Some("replay")).unwrap();
        let stored = std::fs::read(directory.path().join(&path)).unwrap();

        let repeated = write_first_interval(&catalog, 2, Some("replay")).unwrap();

        assert_eq!(repeated, path);
        assert_eq!(std::fs::read(directory.path().join(path)).unwrap(), stored);
    }

    fn race_catalog(object_store: CreateRaceStore) -> ParquetDataCatalog {
        ParquetDataCatalog {
            base_path: "catalog".to_string(),
            original_uri: "memory://".to_string(),
            object_store: Arc::new(object_store),
            session: DataBackendSession::new(5_000),
            batch_size: 5_000,
            compression: parquet::basic::Compression::SNAPPY,
            max_row_group_size: 5_000,
        }
    }

    // Writes one row under the interval (1, 1), so that every call targets the same interval
    fn write_first_interval(
        catalog: &ParquetDataCatalog,
        ts_init: i64,
        replay_identity: Option<&str>,
    ) -> anyhow::Result<PathBuf> {
        catalog.write_parquet_file_checked(
            "quotes/TEST",
            UnixNanos::from(1),
            UnixNanos::from(1),
            &[ts_init_batch(ts_init)],
            false,
            "File",
            None,
            replay_identity,
        )
    }

    fn stored_ts_inits(catalog: &ParquetDataCatalog) -> Vec<i64> {
        let filename = catalog_filename(UnixNanos::from(1), UnixNanos::from(1), None);
        let path = catalog
            .to_object_path(&format!("quotes/TEST/{filename}"))
            .unwrap();
        let (batches, _) = catalog
            .execute_async(|| async {
                read_parquet_from_object_store(catalog.object_store.clone(), &path).await
            })
            .unwrap();
        batches
            .iter()
            .flat_map(|batch| {
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .unwrap()
                    .values()
                    .to_vec()
            })
            .collect()
    }

    fn ts_init_batch(ts_init: i64) -> RecordBatch {
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                "ts_init",
                DataType::Int64,
                false,
            )])),
            vec![Arc::new(Int64Array::from(vec![ts_init]))],
        )
        .unwrap()
    }

    #[rstest]
    fn promotion_propagates_create_errors_other_than_already_exists() {
        let object_store = Arc::new(CreateRaceStore {
            inner: InMemory::new(),
            create_calls: AtomicUsize::new(0),
            already_exists: false,
            fail_head: AtomicBool::new(false),
            ..Default::default()
        });

        let catalog = ParquetDataCatalog {
            base_path: "catalog".to_string(),
            original_uri: "memory://".to_string(),
            object_store: object_store.clone(),
            session: DataBackendSession::new(5_000),
            batch_size: 5_000,
            compression: parquet::basic::Compression::SNAPPY,
            max_row_group_size: 5_000,
        };

        let batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                "ts_init",
                DataType::Int64,
                false,
            )])),
            vec![Arc::new(Int64Array::from(vec![1]))],
        )
        .unwrap();

        let error = catalog
            .write_parquet_file_checked(
                "quotes/TEST",
                UnixNanos::from(1),
                UnixNanos::from(1),
                &[batch],
                true,
                "Promoted file",
                None,
                Some("failing-replay"),
            )
            .unwrap_err();

        assert!(
            format!("{error:#}").contains("injected create failure"),
            "unexpected error: {error:#}"
        );
        assert_eq!(object_store.create_calls.load(Ordering::Relaxed), 1);
    }

    #[rstest]
    #[case::head_failure(true, None)]
    #[case::missing_file(false, Some(false))]
    fn file_exists_propagates_storage_errors_other_than_not_found(
        #[case] fail_head: bool,
        #[case] expected: Option<bool>,
    ) {
        let catalog = ParquetDataCatalog {
            base_path: "catalog".to_string(),
            original_uri: "memory://".to_string(),
            object_store: Arc::new(CreateRaceStore {
                inner: InMemory::new(),
                create_calls: AtomicUsize::new(0),
                already_exists: true,
                fail_head: AtomicBool::new(fail_head),
                ..Default::default()
            }),
            session: DataBackendSession::new(5_000),
            batch_size: 5_000,
            compression: parquet::basic::Compression::SNAPPY,
            max_row_group_size: 5_000,
        };

        let result = catalog.file_exists("quotes/TEST/missing.parquet");

        match expected {
            Some(exists) => assert_eq!(result.unwrap(), exists),
            None => assert!(
                format!("{:#}", result.unwrap_err()).contains("injected head failure"),
                "head failure must propagate"
            ),
        }
    }

    #[rstest]
    fn write_propagates_head_failure_instead_of_writing() {
        let object_store = Arc::new(CreateRaceStore {
            inner: InMemory::new(),
            create_calls: AtomicUsize::new(0),
            already_exists: true,
            fail_head: AtomicBool::new(true),
            ..Default::default()
        });

        let catalog = ParquetDataCatalog {
            base_path: "catalog".to_string(),
            original_uri: "memory://".to_string(),
            object_store: object_store.clone(),
            session: DataBackendSession::new(5_000),
            batch_size: 5_000,
            compression: parquet::basic::Compression::SNAPPY,
            max_row_group_size: 5_000,
        };

        let batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                "ts_init",
                DataType::Int64,
                false,
            )])),
            vec![Arc::new(Int64Array::from(vec![1]))],
        )
        .unwrap();

        let error = catalog
            .write_parquet_file_checked(
                "quotes/TEST",
                UnixNanos::from(1),
                UnixNanos::from(1),
                &[batch],
                true,
                "Data file",
                None,
                None,
            )
            .unwrap_err();

        let stored = catalog
            .execute_async(|| async {
                Ok(object_store
                    .inner
                    .list(None)
                    .collect::<Vec<_>>()
                    .await
                    .len())
            })
            .unwrap();

        assert!(
            format!("{error:#}").contains("injected head failure"),
            "unexpected error: {error:#}"
        );
        assert_eq!(stored, 0);
    }

    #[rstest]
    fn period_consolidation_stops_on_head_failure() {
        let object_store = Arc::new(CreateRaceStore {
            inner: InMemory::new(),
            create_calls: AtomicUsize::new(0),
            already_exists: false,
            fail_head: AtomicBool::new(false),
            create_unsupported: true,
            ..Default::default()
        });

        let mut catalog = ParquetDataCatalog {
            base_path: String::new(),
            original_uri: "s3://test-bucket".to_string(),
            object_store: object_store.clone(),
            session: DataBackendSession::new(5_000),
            batch_size: 5_000,
            compression: parquet::basic::Compression::SNAPPY,
            max_row_group_size: 5_000,
        };

        let quote = |ts: u64| {
            QuoteTick::new(
                InstrumentId::from("ETH/USDT.BINANCE"),
                Price::from("1.0001"),
                Price::from("1.0002"),
                Quantity::from("100"),
                Quantity::from("100"),
                UnixNanos::from(ts),
                UnixNanos::from(ts),
            )
        };

        catalog
            .write_to_parquet(&[quote(1)], None, None, None)
            .unwrap();
        catalog
            .write_to_parquet(&[quote(2)], None, None, None)
            .unwrap();
        object_store.fail_head.store(true, Ordering::Relaxed);

        let error = catalog
            .consolidate_data_by_period(
                &NautilusDataType::QuoteTick.into(),
                Some("ETH/USDT.BINANCE"),
                Some(86_400_000_000_000),
                None,
                None,
                Some(true),
            )
            .unwrap_err();

        let files = catalog
            .query_files(&NautilusDataType::QuoteTick.into(), None, None, None)
            .unwrap();
        assert!(
            format!("{error:#}").contains("injected head failure"),
            "unexpected error: {error:#}"
        );
        assert_eq!(files.len(), 2);
    }

    #[rstest]
    fn write_to_json_normalizes_windows_separators() {
        let catalog = ParquetDataCatalog {
            base_path: String::new(),
            original_uri: "memory://".to_string(),
            object_store: Arc::new(InMemory::new()),
            session: DataBackendSession::new(5_000),
            batch_size: 5_000,
            compression: parquet::basic::Compression::SNAPPY,
            max_row_group_size: 5_000,
        };

        let quote = QuoteTick::new(
            InstrumentId::from("ETH/USDT.BINANCE"),
            Price::from("1.0001"),
            Price::from("1.0002"),
            Quantity::from("100"),
            Quantity::from("100"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        );

        catalog
            .write_to_json(vec![quote], Some(r"data\quotes".into()), true)
            .unwrap();

        let mut keys = catalog
            .execute_async(|| async {
                Ok(catalog
                    .object_store
                    .list(None)
                    .map_ok(|object| object.location.to_string())
                    .try_collect::<Vec<_>>()
                    .await?)
            })
            .unwrap();

        keys.sort();

        assert_eq!(
            keys,
            vec![
                "data/quotes/1970-01-01T00-00-00-000000001Z_1970-01-01T00-00-00-000000001Z.json",
                "data/quotes/1970-01-01T00-00-00-000000001Z_1970-01-01T00-00-00-000000001Z.metadata.json",
            ]
        );
    }
}
