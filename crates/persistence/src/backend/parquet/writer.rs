// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautilustrader.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

//! Feather-staged promoting writer for the Parquet catalog.

use std::{
    fmt::Debug,
    fs::{self, OpenOptions, canonicalize},
    io::ErrorKind,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use nautilus_common::live::block_on_nautilus_with;
use object_store::{
    Error as ObjectStoreError, ObjectStoreExt, PutMode, PutOptions, local::LocalFileSystem,
    path::Path as ObjectPath,
};
use serde::{Deserialize, Serialize};

use super::catalog::ParquetDataCatalog;
use crate::{
    catalog::factory::CatalogConnectConfig,
    common::{
        conversion::FeatherConversionSummary,
        datafusion::identifiers_from_record_batches,
        paths::{
            catalog_data_type_from_session_feather_path, create_local_directory,
            environment_directory, identifier_from_session_feather_path, local_writer_directory,
        },
        storage::{StorageBackend, create_writer_storage},
    },
    writer::{
        factory::{PARQUET_WRITER_FACTORY_NAME, WriterConnectConfig, WriterFactoryRegistry},
        feather::{FEATHER_EXTENSION, FEATHER_REFUSED_EXTENSION, WriterClock},
        materializer::read_feather_record_batches_with_identity,
        promotion::{
            PromotionBackend, PromotionResult, PromotionSession, PromotionWork,
            StagedPromotionBackend, join_results, list_session_files,
        },
        run::{FeatherSessionSource, RunStatus},
        staged::{StagedFeatherWriter, StagedWriter},
        traits::StreamingDataSink,
    },
};

pub(crate) fn register_factory(registry: &mut WriterFactoryRegistry) {
    registry.insert(
        PARQUET_WRITER_FACTORY_NAME.to_string(),
        Arc::new(parquet_writer_factory),
    );
}

fn parquet_writer_factory(
    config: &WriterConnectConfig,
    clock: WriterClock,
) -> anyhow::Result<StreamingDataSink> {
    Ok(Box::new(ParquetWriter::new(config, clock)?))
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "the booleans are independent writer policy and lifecycle flags"
)]
struct ParquetWriter {
    core: StagedFeatherWriter<ParquetPromotionBackend>,
    source: FeatherSessionSource,
    catalog: CatalogConnectConfig,
    interval_ms: Option<u64>,
    promote_on_close: bool,
    delete_feather_after_commit: bool,
    use_ts_event_for_ts_init: bool,
    legacy_manifest_missing: Arc<AtomicBool>,
    run_state: Arc<Mutex<ParquetRunState>>,
    first_write_recorded: bool,
}

impl Debug for ParquetWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(ParquetWriter))
            .field("staging_uri", &self.core.storage.original_uri)
            .field("catalog_uri", &self.catalog.uri)
            .field("interval_ms", &self.interval_ms)
            .finish_non_exhaustive()
    }
}

impl ParquetWriter {
    fn new(config: &WriterConnectConfig, clock: WriterClock) -> anyhow::Result<Self> {
        let catalog = config
            .required_catalog(PARQUET_WRITER_FACTORY_NAME)?
            .clone();
        let storage = create_writer_storage(&config.uri)?;
        let session = StagedFeatherWriter::<ParquetPromotionBackend>::required_session(
            &storage.original_uri,
            "Parquet writer URI",
        )?;
        let source_root = Self::promotion_root(&storage.original_uri, &session)?;
        let source_storage = create_writer_storage(&source_root)?;
        let source =
            FeatherSessionSource::new(source_storage, session.environment, session.instance_id);

        // A Parquet catalog opens only an existing local directory, so the writer creates the one
        // it promotes into, then opens it now rather than failing at the first promotion
        create_local_directory(&catalog.uri)?;

        let legacy_manifest_missing = Arc::new(AtomicBool::new(false));

        super::open_catalog(&catalog)?;

        // Only interval promotion seals files that later rows can still share a `ts_init` with,
        // and with `use_ts_event_for_ts_init` the catalog orders rows by `ts_event`, which rows
        // staged under different `ts_init` values can share, so holding them back would split them.
        let hold_newest = config
            .promotion_interval_ms
            .is_some_and(|interval_ms| interval_ms > 0)
            && !config.use_ts_event_for_ts_init;

        let mut core = StagedFeatherWriter::new(
            storage.clone(),
            &source,
            clock,
            config.rotation_config.clone(),
            None,
            config.flush_interval_ms,
            config.record_filter.clone(),
            hold_newest,
        )?;

        let refused = list_session_files(
            &source.storage,
            source.environment,
            &source.instance_id,
            FEATHER_REFUSED_EXTENSION,
        )?;
        let has_refused_files = !refused.is_empty();

        if has_refused_files {
            log::warn!(
                "Parquet found refused Feather file(s) under run session '{}', which promotion \
                 skips until restored: {refused:?}",
                storage.original_uri
            );
        }

        let mut run_state = ParquetRunState::new(storage, has_refused_files);
        run_state.publish(&source, RunStatus::InProgress, has_refused_files)?;
        let run_state = Arc::new(Mutex::new(run_state));
        let timer_run_state = Arc::clone(&run_state);
        let timer_catalog = catalog.clone();
        core.warn_if_orphan_feather_present("Parquet");
        let timer_legacy_manifest_missing = Arc::clone(&legacy_manifest_missing);
        core.start_promotion_timer(
            config.promotion_interval_ms,
            source.clone(),
            "parquet-promotion",
            move || {
                ParquetPromotionBackend::new(
                    &timer_catalog,
                    Arc::clone(&timer_legacy_manifest_missing),
                    Arc::clone(&timer_run_state),
                )
            },
            config.use_ts_event_for_ts_init,
            config.delete_feather_after_promotion,
        )?;

        Ok(Self {
            core,
            catalog,
            source,
            interval_ms: config.promotion_interval_ms,
            promote_on_close: config.promote_on_close,
            delete_feather_after_commit: config.delete_feather_after_promotion,
            use_ts_event_for_ts_init: config.use_ts_event_for_ts_init,
            legacy_manifest_missing,
            run_state,
            first_write_recorded: has_refused_files,
        })
    }

    fn promotion_root(uri: &str, session: &PromotionSession) -> anyhow::Result<String> {
        let run = local_writer_directory(uri)?;
        let resolved_run = canonicalize(&run)?;
        let environment = environment_directory(session.environment);
        let parsed_root = local_writer_directory(&session.root_uri)?;
        let parsed_run = parsed_root.join(environment).join(&session.instance_id);

        // Keep the replay identity when the parsed and native run paths point to the same directory
        if canonicalize(parsed_run).is_ok_and(|path| path == resolved_run) {
            return Ok(session.root_uri.clone());
        }

        for run in [&run, &resolved_run] {
            if let Some(root) = run.parent().and_then(Path::parent) {
                let candidate = root.join(environment).join(&session.instance_id);
                if canonicalize(candidate).is_ok_and(|path| path == resolved_run) {
                    return Ok(root.to_string_lossy().into_owned());
                }
            }
        }

        anyhow::bail!("Cannot locate the Parquet staging root for '{uri}'")
    }

    fn mark_non_empty(&mut self) -> anyhow::Result<()> {
        if self.first_write_recorded {
            return Ok(());
        }

        let mut state = self
            .run_state
            .lock()
            .expect("Parquet run state lock poisoned");

        if !state.has_data || state.needs_publication {
            let status = state.status;
            state.publish(&self.source, status, true)?;
        }

        self.first_write_recorded = true;
        Ok(())
    }

    fn interval_ns(&self) -> Option<u64> {
        self.interval_ms
            .filter(|interval_ms| *interval_ms > 0)
            .map(|interval_ms| interval_ms.saturating_mul(1_000_000))
    }

    fn prepare_promotion(&self) -> anyhow::Result<Option<PromotionWork<ParquetPromotionBackend>>> {
        self.core.prepare_promotion(
            || {
                ParquetPromotionBackend::new(
                    &self.catalog,
                    Arc::clone(&self.legacy_manifest_missing),
                    Arc::clone(&self.run_state),
                )
            },
            self.source.clone(),
            self.use_ts_event_for_ts_init,
            self.delete_feather_after_commit,
        )
    }

    // Finalizes every result, so one failed promotion does not hide the files another refused
    fn finalize_all(
        &mut self,
        results: impl IntoIterator<Item = PromotionResult>,
    ) -> anyhow::Result<Vec<FeatherConversionSummary>> {
        let mut converted = Vec::new();
        let mut retry_manifest = false;
        let outcomes = results
            .into_iter()
            .map(|result| {
                retry_manifest |= result.converted.is_err() && !result.run_state_recorded;
                self.core
                    .finalize_promotion(result)
                    .map(|summaries| converted.extend(summaries))
            })
            .collect::<Vec<_>>();

        if retry_manifest {
            self.retry_manifest();
        }

        join_results(outcomes)?;
        Ok(converted)
    }

    fn drain_completed(&mut self) -> anyhow::Result<Vec<FeatherConversionSummary>> {
        let results = self.core.promotion_driver.drain_completed()?;
        self.finalize_all(results)
    }

    fn wait(&mut self) -> anyhow::Result<Vec<FeatherConversionSummary>> {
        let results = self.core.promotion_driver.wait()?;
        let outcome = self.finalize_all(results);
        self.retry_manifest();
        outcome
    }

    fn retry_manifest(&self) {
        let mut state = self
            .run_state
            .lock()
            .expect("Parquet run state lock poisoned");

        if let Err(e) = state.publish_pending(&self.source) {
            log::warn!(
                "Failed to record Parquet run {} state: {e}",
                state.status.as_str()
            );
        }
    }

    fn promote_now(&mut self) -> anyhow::Result<Vec<FeatherConversionSummary>> {
        let mut converted = self.wait()?;
        if let Some(work) = self.prepare_promotion()? {
            converted.extend(self.finalize_all([work.execute()])?);
        }

        Ok(converted)
    }
}

impl StagedWriter for ParquetWriter {
    type Backend = ParquetPromotionBackend;

    fn staged(&mut self) -> &mut StagedFeatherWriter<Self::Backend> {
        &mut self.core
    }

    fn mark_non_empty(&mut self) -> anyhow::Result<()> {
        Self::mark_non_empty(self)
    }

    fn maybe_promote(&mut self) -> anyhow::Result<()> {
        self.drain_completed()?;

        let Some(interval_ns) = self.interval_ns() else {
            return Ok(());
        };

        let now = self.core.clock.timestamp_ns();
        if !self.core.promotion_driver.is_due(now, interval_ns) {
            return Ok(());
        }

        // A due check starts the next interval even when it finds nothing or fails,
        // otherwise every later message would seal and open the catalog again
        self.core.promotion_driver.mark_committed_at(now);

        if let Some(work) = self.prepare_promotion()? {
            self.core
                .promotion_driver
                .submit(work, "parquet-promotion")?;
        }

        Ok(())
    }

    fn wait_for_promotions(&mut self) -> anyhow::Result<Vec<FeatherConversionSummary>> {
        self.wait()
    }

    fn promote_on_flush(&self) -> bool {
        self.interval_ns().is_some_and(|interval_ns| {
            self.core
                .promotion_driver
                .is_due(self.core.clock.timestamp_ns(), interval_ns)
        })
    }

    fn promote_on_close(&self) -> bool {
        self.promote_on_close
    }

    fn promote_now(&mut self) -> anyhow::Result<Vec<FeatherConversionSummary>> {
        Self::promote_now(self)
    }

    fn record_completed(&mut self) {
        let mut state = self
            .run_state
            .lock()
            .expect("Parquet run state lock poisoned");
        let has_data = state.has_data;

        if state.status == RunStatus::InProgress
            && let Err(e) = state.publish(&self.source, RunStatus::Completed, has_data)
        {
            log::warn!("Failed to complete Parquet run manifest: {e}");
        }
    }
}

impl Drop for ParquetWriter {
    fn drop(&mut self) {
        self.core.stop_promotion_timer();

        let promotion_failed = if let Err(e) = self.wait() {
            log::warn!("ParquetWriter dropped with pending promotion error: {e}");
            true
        } else {
            false
        };

        let mut state = self
            .run_state
            .lock()
            .expect("Parquet run state lock poisoned");
        let has_data = state.has_data;

        if state.status == RunStatus::InProgress {
            let status = if promotion_failed || !self.core.is_closed().unwrap_or(false) {
                RunStatus::Failed
            } else {
                RunStatus::Completed
            };

            if let Err(e) = state.publish(&self.source, status, has_data) {
                log::warn!(
                    "Failed to record Parquet run {} state during drop: {e}",
                    status.as_str()
                );
            }
        }
    }
}

struct ParquetRunState {
    storage: StorageBackend,
    status: RunStatus,
    has_data: bool,
    has_refused_files: bool,
    needs_publication: bool,
}

impl ParquetRunState {
    fn new(storage: StorageBackend, has_refused_files: bool) -> Self {
        Self {
            storage,
            status: RunStatus::InProgress,
            has_data: has_refused_files,
            has_refused_files,
            needs_publication: false,
        }
    }

    fn publish(
        &mut self,
        source: &FeatherSessionSource,
        status: RunStatus,
        has_data: bool,
    ) -> anyhow::Result<()> {
        self.status = if self.has_refused_files {
            RunStatus::Failed
        } else {
            status
        };
        self.has_data = has_data;
        self.needs_publication = true;
        self.publish_pending(source)
    }

    fn publish_pending(&mut self, source: &FeatherSessionSource) -> anyhow::Result<()> {
        if !self.needs_publication {
            return Ok(());
        }

        // The writer and promotion workers hold this run's state lock through publication
        block_on_nautilus_with(|| {
            self.storage.write_current_run_manifest(
                source.environment,
                &source.instance_id,
                self.status,
                !self.has_data,
            )
        })?;
        self.needs_publication = false;
        Ok(())
    }
}

const PROMOTION_MANIFEST: &str = "_nautilus_promotions.json";
const PROMOTION_MARKERS: &str = "_nautilus_promotions";

struct ParquetPromotionBackend {
    catalog: ParquetDataCatalog,
    legacy_manifest_missing: Arc<AtomicBool>,
    run_state: Arc<Mutex<ParquetRunState>>,
}

impl ParquetPromotionBackend {
    fn new(
        catalog: &CatalogConnectConfig,
        legacy_manifest_missing: Arc<AtomicBool>,
        run_state: Arc<Mutex<ParquetRunState>>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            catalog: super::open_catalog(catalog)?,
            legacy_manifest_missing,
            run_state,
        })
    }

    fn manifest_path(&self) -> ObjectPath {
        self.catalog_path(PROMOTION_MANIFEST)
    }

    fn manifest(&self) -> anyhow::Result<ParquetPromotionManifest> {
        if self.legacy_manifest_missing.load(Ordering::Relaxed) {
            return Ok(ParquetPromotionManifest::default());
        }

        let path = self.manifest_path();
        block_on_nautilus_with(|| async {
            let result = match self.catalog.object_store.get(&path).await {
                Ok(result) => result,
                Err(ObjectStoreError::NotFound { .. }) => {
                    self.legacy_manifest_missing.store(true, Ordering::Relaxed);
                    return Ok(ParquetPromotionManifest::default());
                }
                Err(e) => return Err(e.into()),
            };

            Ok(serde_json::from_slice(&result.bytes().await?)?)
        })
    }

    fn marker_path(&self, identity: &str) -> ObjectPath {
        let digest = blake3::hash(identity.as_bytes()).to_hex();
        self.catalog_path(&format!("{PROMOTION_MARKERS}/{digest}.json"))
    }

    fn catalog_path(&self, path: &str) -> ObjectPath {
        let base = self.catalog.base_path.trim_matches('/');
        if base.is_empty() {
            ObjectPath::from(path)
        } else {
            ObjectPath::from(format!("{base}/{path}"))
        }
    }

    fn identity_recorded(&self, identity: &str) -> anyhow::Result<bool> {
        let path = self.marker_path(identity);

        let marker_exists = block_on_nautilus_with(|| async {
            match self.catalog.object_store.head(&path).await {
                Ok(_) => Ok::<bool, anyhow::Error>(true),
                Err(ObjectStoreError::NotFound { .. }) => Ok(false),
                Err(e) => Err(anyhow::Error::from(e)),
            }
        })?;

        Ok(marker_exists
            || self
                .manifest()?
                .identities
                .iter()
                .any(|item| item == identity))
    }

    fn record_identity(&self, identity: &str) -> anyhow::Result<()> {
        let bytes = serde_json::to_vec(identity)?;
        let path = self.marker_path(identity);
        block_on_nautilus_with(|| async {
            match self
                .catalog
                .object_store
                .put_opts(
                    &path,
                    bytes.into(),
                    PutOptions {
                        mode: PutMode::Create,
                        ..Default::default()
                    },
                )
                .await
            {
                Ok(_) | Err(ObjectStoreError::AlreadyExists { .. }) => Ok(()),
                Err(e) => Err(e.into()),
            }
        })
    }
}

impl PromotionBackend for ParquetPromotionBackend {
    type Source = FeatherSessionSource;

    const NAME: &'static str = "Parquet";

    fn convert_file(
        &mut self,
        source: &Self::Source,
        file: &str,
        use_ts_event_for_ts_init: bool,
        _record_promoted: bool,
    ) -> anyhow::Result<Option<FeatherConversionSummary>> {
        let object_path = ObjectPath::parse(file)?;

        let read = block_on_nautilus_with(|| {
            read_feather_record_batches_with_identity(
                source.storage.object_store.clone(),
                &object_path,
            )
        })?;

        let identifiers = identifiers_from_record_batches(&read.batches)
            .ok()
            .filter(|identifiers| !identifiers.is_empty());
        let identity = feather_replay_identity(
            &source.storage.original_uri,
            file,
            &read.content_hash,
            identifiers.as_deref(),
        );

        if self.identity_recorded(&identity)? {
            let identifier = match identifiers {
                Some(mut identifiers) if identifiers.len() == 1 => identifiers.pop(),
                Some(_) => None,
                None => identifier_from_session_feather_path(
                    file,
                    source.environment,
                    &source.instance_id,
                ),
            };

            return Ok(Some(FeatherConversionSummary {
                data_type: catalog_data_type_from_session_feather_path(
                    file,
                    source.environment,
                    &source.instance_id,
                )?,
                identifier,
                feather_path: file.to_string(),
                native_version: None,
                unmatched_identifiers: None,
            }));
        }

        let summary = self.catalog.promote_feather_file(
            source,
            file,
            read.batches,
            use_ts_event_for_ts_init,
            &identity,
        )?;

        // Consolidation can replace each source's original Parquet output
        if summary.is_some() {
            self.record_identity(&identity)?;
        }

        Ok(summary)
    }

    fn delete_file(&mut self, source: &Self::Source, file: &str) -> anyhow::Result<()> {
        let object_path = ObjectPath::parse(file)?;
        block_on_nautilus_with(|| async {
            source.storage.object_store.delete(&object_path).await?;
            Ok::<(), anyhow::Error>(())
        })
    }

    fn set_aside_file(&mut self, source: &Self::Source, file: &str) -> anyhow::Result<String> {
        let stem = file
            .strip_suffix(FEATHER_EXTENSION)
            .ok_or_else(|| anyhow::anyhow!("Staged file '{file}' is not a Feather file"))?;
        let root = local_writer_directory(&source.storage.original_uri)?;
        let staging = LocalFileSystem::new_with_prefix(&root)?;
        let from = staging.path_to_filesystem(&ObjectPath::parse(file)?)?;
        let run = root
            .join(environment_directory(source.environment))
            .join(&source.instance_id);
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(run.join("_nautilus_feather_refusal.lock"))?;

        // Separate writers can choose the same numbered name for a run
        lock.lock()?;
        let mut state = self
            .run_state
            .lock()
            .expect("Parquet run state lock poisoned");
        let mut attempt = 0_u64;
        let refused = loop {
            let refused = if attempt == 0 {
                format!("{stem}{FEATHER_REFUSED_EXTENSION}")
            } else {
                format!("{stem}{attempt}.{FEATHER_REFUSED_EXTENSION}")
            };
            let to = staging.path_to_filesystem(&ObjectPath::parse(&refused)?)?;

            match fs::symlink_metadata(&to) {
                Ok(_) => attempt += 1,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    fs::rename(&from, &to)?;
                    break refused;
                }
                Err(e) => return Err(e.into()),
            }
        };

        state.has_refused_files = true;
        state.status = RunStatus::Failed;
        state.has_data = true;
        state.needs_publication = true;
        Ok(refused)
    }
}

impl StagedPromotionBackend for ParquetPromotionBackend {
    const REQUIRES_SESSION: bool = true;

    fn record_run_state(
        &mut self,
        source: &FeatherSessionSource,
        _staging_uri: &str,
        status: RunStatus,
        empty: bool,
        _error: Option<&str>,
    ) -> anyhow::Result<()> {
        let mut state = self
            .run_state
            .lock()
            .expect("Parquet run state lock poisoned");
        state.publish(source, status, !empty)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ParquetPromotionManifest {
    identities: Vec<String>,
}

fn feather_replay_identity(
    source_uri: &str,
    source_path: &str,
    content_hash: &str,
    identifiers: Option<&[String]>,
) -> String {
    let mut identifiers = identifiers.map(<[String]>::to_vec);
    if let Some(identifiers) = identifiers.as_mut() {
        identifiers.sort();
        identifiers.dedup();
    }

    let identity = serde_json::json!({
        "source_uri": source_uri,
        "source_path": source_path,
        "content_hash": content_hash,
        "identifiers": identifiers,
    });
    format!(
        "nautilus-feather:{}",
        blake3::hash(identity.to_string().as_bytes()).to_hex(),
    )
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::atomic::AtomicU64,
    };

    use arrow::datatypes::SchemaRef;
    use nautilus_common::enums::Environment;
    use nautilus_core::{Params, UnixNanos};
    use nautilus_model::{
        data::{
            Bar, BarType, BookOrder, Data, DataBatch, NautilusDataType, NautilusRecordType,
            OrderBookDelta, QuoteTick,
        },
        enums::{BookAction, OrderSide, RecordFlag},
        identifiers::InstrumentId,
        types::{ERROR_PRICE, Price, Quantity},
    };
    use nautilus_serialization::arrow::{DecodeTypedFromRecordBatch, EncodeToRecordBatch};
    use object_store::memory::InMemory;
    use parquet::{
        basic::Compression,
        file::{
            metadata::RowGroupMetaData,
            reader::{FileReader, SerializedFileReader},
        },
    };
    use rstest::rstest;
    use tempfile::TempDir;

    use super::*;
    use crate::{
        backend::parquet::{io::read_parquet_from_object_store, paths::timestamps_to_filename},
        catalog::traits::{CatalogQuery, CatalogReader},
        common::{
            paths::normalize_path_to_uri,
            storage::{RUN_MANIFEST_FILENAME, create_storage_backend_from_path},
        },
        config::{CatalogCompression, DataCatalogConfig},
        test_data::RustTestHashMapCustomData,
        writer::{
            feather::{FEATHER_PARTIAL_EXTENSION, FeatherWriter, RotationConfig},
            promotion::{
                list_session_feather_files, schedule_new_paths, tests::assert_scheduled_count,
            },
            traits::StreamingSink,
        },
    };

    #[rstest]
    fn parquet_default_close_promotes_and_honors_source_retention(
        #[values(false, true)] delete_source: bool,
    ) {
        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest").join("run-1");
        let mut config =
            WriterConnectConfig::new(staging.to_string_lossy(), Some(local_catalog(&directory)));
        config.delete_feather_after_promotion = delete_source;
        let mut sink =
            parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
                .unwrap();
        let quote = sample_quote();
        let mut second = quote;
        second.instrument_id = InstrumentId::from("BTC/USD.SIM");
        second.bid_price = Price::from("100.1234");
        second.ask_price = Price::from("100.5678");
        second.ts_init = UnixNanos::from(24);
        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();
        sink.write_data(Data::Quote(quote)).unwrap();
        sink.write_data(Data::Quote(second)).unwrap();
        sink.flush().unwrap();
        let before = catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::QuoteTick))
            .unwrap();
        sink.close().unwrap();
        let after = catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::QuoteTick))
            .unwrap();
        let storage = create_storage_backend_from_path(staging.to_str().unwrap(), None).unwrap();
        let staged = block_on_nautilus_with(|| storage.list_files("", None))
            .unwrap()
            .into_iter()
            .filter(|path| path.ends_with(".feather"))
            .count();
        assert!(before.is_empty());

        let DataBatch::Quote(rows) = after else {
            panic!("expected quotes")
        };

        assert_eq!(rows.as_ref(), &[quote, second]);
        assert_eq!(staged, usize::from(!delete_source));
    }

    #[rstest]
    fn parquet_writer_recovers_partial_files_at_startup() {
        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest").join("run-recover");
        let quote = sample_quote();

        // A writer that exited before sealing leaves its flushed stream as a partial file
        let mut crashed = FeatherWriter::new(
            staging.clone(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::NoRotation,
            None,
            None,
        );
        crashed.write(quote).unwrap();
        crashed.close().unwrap();
        let sealed = staging.join("quotes").join("quotes_0.feather");
        std::fs::rename(&sealed, sealed.with_extension(FEATHER_PARTIAL_EXTENSION)).unwrap();

        let config =
            WriterConnectConfig::new(staging.to_string_lossy(), Some(local_catalog(&directory)));
        let mut sink =
            parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
                .unwrap();
        sink.close().unwrap();

        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();
        let rows = catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::QuoteTick))
            .unwrap();

        let DataBatch::Quote(rows) = rows else {
            panic!("expected quotes")
        };

        assert_eq!(rows.as_ref(), &[quote]);
    }

    #[rstest]
    fn parquet_close_promotes_per_identifier_file_with_non_ascii_identifier(
        #[values(false, true)] delete_source: bool,
    ) {
        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest").join("run-1");
        let (quote, staged_file) = stage_per_identifier_quote(&staging);
        let mut config =
            WriterConnectConfig::new(staging.to_string_lossy(), Some(local_catalog(&directory)));
        config.delete_feather_after_promotion = delete_source;
        let mut sink =
            parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
                .unwrap();

        sink.close().unwrap();

        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();

        let DataBatch::Quote(rows) = catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::QuoteTick))
            .unwrap()
        else {
            panic!("expected quotes")
        };

        assert_eq!(rows.as_ref(), &[quote]);
        assert_eq!(staged_file.exists(), !delete_source);
    }

    #[rstest]
    fn parquet_manual_conversion_reads_per_identifier_file_with_non_ascii_identifier() {
        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest").join("run-1");
        let (quote, _) = stage_per_identifier_quote(&staging);
        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();

        catalog
            .convert_stream_to_data(
                "run-1",
                &NautilusDataType::QuoteTick.into(),
                Environment::Backtest,
                None,
                false,
            )
            .unwrap();

        let DataBatch::Quote(rows) = catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::QuoteTick))
            .unwrap()
        else {
            panic!("expected quotes")
        };

        assert_eq!(rows.as_ref(), &[quote]);
    }

    #[rstest]
    fn parquet_promotion_writes_non_ascii_identifier_to_object_store() {
        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest").join("run-1");
        let (quote, staged_file) = stage_per_identifier_quote(&staging);

        let source = FeatherSessionSource::new(
            create_storage_backend_from_path(directory.path().to_str().unwrap(), None).unwrap(),
            Environment::Backtest,
            "run-1",
        );

        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();
        catalog.base_path = "catalog".to_string();
        catalog.original_uri = "s3://test-bucket/catalog".to_string();
        catalog.object_store = Arc::new(InMemory::new());

        let mut backend = ParquetPromotionBackend {
            catalog,
            legacy_manifest_missing: Arc::default(),
            run_state: test_run_state(&directory),
        };

        let files =
            list_session_feather_files(&source.storage, Environment::Backtest, "run-1").unwrap();

        for file in &files {
            backend.convert_file(&source, file, false, true).unwrap();
            backend.delete_file(&source, file).unwrap();
        }

        let DataBatch::Quote(rows) = backend
            .catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::QuoteTick))
            .unwrap()
        else {
            panic!("expected quotes")
        };

        assert_eq!(files.len(), 1);
        assert_eq!(rows.as_ref(), &[quote]);
        assert!(!staged_file.exists());
    }

    #[rstest]
    #[case("backtest")]
    #[case("sandbox")]
    #[case("live")]
    fn parquet_close_promotes_into_missing_local_catalog(#[case] environment: &str) {
        let directory = TempDir::new().unwrap();
        let staging = directory
            .path()
            .join("stream")
            .join(environment)
            .join("run-1");
        let catalog_path = directory.path().join("charts").join("catalog");

        let config = WriterConnectConfig::new(
            staging.to_string_lossy(),
            Some(CatalogConnectConfig::new(
                catalog_path.to_string_lossy(),
                None,
            )),
        );
        let mut sink =
            parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
                .unwrap();
        let quote = sample_quote();

        sink.write_data(Data::Quote(quote)).unwrap();
        sink.close().unwrap();

        let mut catalog = ParquetDataCatalog::builder()
            .uri(&catalog_path)
            .build()
            .unwrap();

        let DataBatch::Quote(rows) = catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::QuoteTick))
            .unwrap()
        else {
            panic!("expected quotes")
        };

        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(staging.join(RUN_MANIFEST_FILENAME)).unwrap())
                .unwrap();

        assert_eq!(rows.as_ref(), &[quote]);
        assert_eq!(manifest["kind"], environment);
        assert_eq!(manifest["status"], "promoted");
        assert!(!catalog_path.join(environment).exists());
    }

    #[rstest]
    #[case::non_ascii("run-é")]
    #[case::space("run 1")]
    #[case::fragment("run#1")]
    fn parquet_writer_rejects_run_id_that_paths_encode(#[case] run_id: &str) {
        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest").join(run_id);
        let config =
            WriterConnectConfig::new(staging.to_string_lossy(), Some(local_catalog(&directory)));

        let error = parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
            .unwrap_err();

        let staging_uri = normalize_path_to_uri(&staging.to_string_lossy()).unwrap();
        assert_eq!(
            error.to_string(),
            format!(
                "Parquet writer URI '{staging_uri}' has a run ID that object-store paths \
                 percent-encode; use a run ID without spaces, non-ASCII, or reserved characters",
            )
        );
    }

    #[rstest]
    #[case::windows_separators(r"file:///C:\catalog\backtest\run-1", "file:///C:/catalog")]
    #[case::windows_trailing_separator(r"file:///C:\catalog\backtest\run-1\", "file:///C:/catalog")]
    #[case::trailing_separator("file:///tmp/catalog/backtest/run-1/", "file:///tmp/catalog")]
    #[case::relative_uri("file://stream/backtest/run-1", "file://stream/")]
    #[case::nested_relative_uri("file://stream/./archive/backtest/run-1", "file://stream/archive")]
    #[case::parent_components(
        "file:///tmp/unused/../catalog/backtest/run-1",
        "file:///tmp/catalog"
    )]
    fn parquet_writer_session_accepts_separator_forms(#[case] uri: &str, #[case] root_uri: &str) {
        let session = StagedFeatherWriter::<ParquetPromotionBackend>::required_session(
            uri,
            "Parquet writer URI",
        )
        .unwrap();

        assert_eq!(
            session,
            PromotionSession {
                root_uri: root_uri.to_string(),
                environment: Environment::Backtest,
                instance_id: "run-1".to_string(),
            }
        );
    }

    #[rstest]
    fn parquet_writer_requires_a_catalog() {
        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest").join("run-1");
        let config = WriterConnectConfig::new(staging.to_string_lossy(), None);

        let error = parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Parquet writer requires a promotion catalog"
        );
        assert!(!staging.exists());
    }

    // Opening an S3 store needs no network, and a run with no data promotes nothing, so the
    // writer records the run as completed when dropped
    #[cfg(feature = "cloud")]
    #[rstest]
    fn parquet_writer_stages_locally_for_a_remote_catalog() {
        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest").join("run-1");

        let config = WriterConnectConfig::new(
            staging.to_string_lossy(),
            Some(CatalogConnectConfig::new("s3://bucket/catalog", None)),
        );

        let mut sink =
            parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
                .unwrap();
        sink.close().unwrap();
        drop(sink);

        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(staging.join(RUN_MANIFEST_FILENAME)).unwrap())
                .unwrap();
        assert_eq!(manifest["kind"], "backtest");
        assert_eq!(manifest["instance_id"], "run-1");
        assert_eq!(manifest["status"], "completed");
        assert_eq!(manifest["empty"], true);
    }

    #[rstest]
    fn parquet_promotion_writes_the_direct_write_schema() {
        let directory = TempDir::new().unwrap();

        let config = WriterConnectConfig::new(
            directory
                .path()
                .join("backtest/run-schema")
                .to_string_lossy(),
            Some(local_catalog(&directory)),
        );
        let mut sink =
            parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
                .unwrap();
        let quote = sample_quote();
        sink.write_data(Data::Quote(quote)).unwrap();
        sink.close().unwrap();

        let promoted = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();
        let direct_directory = TempDir::new().unwrap();
        let direct = ParquetDataCatalog::builder()
            .uri(direct_directory.path())
            .build()
            .unwrap();
        direct.write_to_parquet(&[quote], None, None, None).unwrap();

        assert_eq!(
            quote_file_schema(&promoted).fields(),
            quote_file_schema(&direct).fields(),
        );
    }

    #[rstest]
    fn parquet_promotion_honors_catalog_settings() {
        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest").join("run-1");
        let catalog = DataCatalogConfig::builder()
            .path(directory.path().to_string_lossy().to_string())
            .batch_size(7)
            .compression(CatalogCompression::Uncompressed)
            .max_row_group_size(1)
            .build()
            .unwrap()
            .connect_config();
        let backend =
            ParquetPromotionBackend::new(&catalog, Arc::default(), test_run_state(&directory))
                .unwrap();

        let config = WriterConnectConfig::new(staging.to_string_lossy(), Some(catalog));
        let mut sink =
            parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
                .unwrap();
        let quote = sample_quote();
        sink.write_data(Data::Quote(quote)).unwrap();
        sink.write_data(Data::Quote(QuoteTick {
            ts_event: UnixNanos::from(29),
            ts_init: UnixNanos::from(31),
            ..quote
        }))
        .unwrap();

        sink.close().unwrap();

        let files = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap()
            .query_files(&NautilusDataType::QuoteTick.into(), None, None, None)
            .unwrap();
        let reader = SerializedFileReader::new(
            std::fs::File::open(directory.path().join(&files[0])).unwrap(),
        )
        .unwrap();
        let metadata = reader.metadata();

        assert_eq!(backend.catalog.batch_size, 7);
        assert_eq!(files.len(), 1);
        assert_eq!(metadata.num_row_groups(), 2);
        assert!(
            metadata
                .row_groups()
                .iter()
                .flat_map(RowGroupMetaData::columns)
                .all(|column| column.compression() == Compression::UNCOMPRESSED)
        );
    }

    #[rstest]
    fn parquet_writer_rejects_unknown_catalog_param() {
        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest").join("run-1");
        let mut catalog = local_catalog(&directory);
        let params = Params::new([("compression".to_string(), serde_json::json!(0))].into());
        catalog.params = Some(params);

        let config = WriterConnectConfig::new(staging.to_string_lossy(), Some(catalog));
        let error = parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Unknown Parquet catalog param 'compression': this catalog takes no params"
        );
    }

    fn quote_file_schema(catalog: &ParquetDataCatalog) -> SchemaRef {
        let files = catalog
            .query_files(&NautilusDataType::QuoteTick.into(), None, None, None)
            .unwrap();
        assert_eq!(files.len(), 1);

        let path = ObjectPath::from(files[0].as_str());

        let (_, schema) = block_on_nautilus_with(|| {
            read_parquet_from_object_store(catalog.object_store.clone(), &path)
        })
        .unwrap();

        schema
    }

    #[rstest]
    #[case(None)]
    #[case(Some(0))]
    #[case(Some(1))]
    fn parquet_interval_uses_test_clock_and_close_can_leave_staged_data(
        #[case] interval: Option<u64>,
    ) {
        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest").join("run-2");
        let mut config =
            WriterConnectConfig::new(staging.to_string_lossy(), Some(local_catalog(&directory)));
        config.promotion_interval_ms = interval;
        config.promote_on_close = false;
        let clock = Arc::new(AtomicU64::new(0));
        let mut sink =
            parquet_writer_factory(&config, WriterClock::Test(Arc::clone(&clock))).unwrap();
        let quote = sample_quote();
        let later = QuoteTick {
            ts_init: UnixNanos::from(29),
            ..quote
        };
        sink.write_data(Data::Quote(quote)).unwrap();
        sink.write_data(Data::Quote(later)).unwrap();
        clock.store(1_000_000, Ordering::Relaxed);
        sink.flush().unwrap();
        sink.close().unwrap();
        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();
        let before_manual = catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::QuoteTick))
            .unwrap();

        if interval != Some(1) {
            catalog
                .convert_stream_to_data(
                    "run-2",
                    &NautilusDataType::QuoteTick.into(),
                    Environment::Backtest,
                    None,
                    false,
                )
                .unwrap();
        }

        let after = catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::QuoteTick))
            .unwrap();
        assert_eq!(before_manual.len(), usize::from(interval == Some(1)));

        let DataBatch::Quote(rows) = after else {
            panic!("expected quotes")
        };

        // The interval promotion leaves the newest quote staged, and close leaves it there
        if interval == Some(1) {
            assert_eq!(rows.as_ref(), &[quote]);
        } else {
            assert_eq!(rows.as_ref(), &[quote, later]);
        }
    }

    #[rstest]
    fn due_promotion_without_staged_files_skips_catalog_and_waits_for_next_interval() {
        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest").join("run-idle");
        let mut config =
            WriterConnectConfig::new(staging.to_string_lossy(), Some(local_catalog(&directory)));
        config.promotion_interval_ms = Some(1);
        let clock = Arc::new(AtomicU64::new(0));
        let mut writer =
            ParquetWriter::new(&config, WriterClock::Test(Arc::clone(&clock))).unwrap();

        // Any catalog open fails from here, so an empty promotion must not open one
        writer.catalog.params = Some(Params::new(
            [("compression".to_string(), serde_json::json!(0))].into(),
        ));

        clock.store(1_000_000, Ordering::Relaxed);
        writer.maybe_promote().unwrap();

        // Data staged during the idle interval promotes once the next interval is due, except the
        // newest row.
        writer.catalog.params = None;
        writer.core.write_data(Data::Quote(sample_quote())).unwrap();
        writer.core.write_data(Data::Quote(quote_at(29))).unwrap();
        writer.maybe_promote().unwrap();
        assert!(writer.wait().unwrap().is_empty());

        clock.store(2_000_000, Ordering::Relaxed);
        writer.maybe_promote().unwrap();
        assert_eq!(writer.wait().unwrap().len(), 1);
    }

    #[rstest]
    fn failed_catalog_open_seals_once_per_interval_and_keeps_files_retryable() {
        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest").join("run-failing");
        let mut config =
            WriterConnectConfig::new(staging.to_string_lossy(), Some(local_catalog(&directory)));
        config.promotion_interval_ms = Some(1);
        let clock = Arc::new(AtomicU64::new(0));
        let mut writer =
            ParquetWriter::new(&config, WriterClock::Test(Arc::clone(&clock))).unwrap();

        let quotes = (1..=5)
            .map(|timestamp| QuoteTick {
                ts_event: UnixNanos::from(timestamp),
                ts_init: UnixNanos::from(timestamp),
                ..sample_quote()
            })
            .collect::<Vec<_>>();

        let sealed_count = |writer: &ParquetWriter| {
            list_session_feather_files(&writer.source.storage, Environment::Backtest, "run-failing")
                .unwrap()
                .len()
        };

        // Any catalog open fails from here
        writer.catalog.params = Some(Params::new(
            [("compression".to_string(), serde_json::json!(0))].into(),
        ));

        writer.write_data(Data::Quote(quotes[0])).unwrap();
        clock.store(1_000_000, Ordering::Relaxed);
        let first_error = writer.write_data(Data::Quote(quotes[1])).unwrap_err();
        writer.write_data(Data::Quote(quotes[2])).unwrap();
        let sealed_first_interval = sealed_count(&writer);

        clock.store(2_000_000, Ordering::Relaxed);
        let second_error = writer.write_data(Data::Quote(quotes[3])).unwrap_err();
        writer.write_data(Data::Quote(quotes[4])).unwrap();
        let sealed_second_interval = sealed_count(&writer);

        writer.catalog.params = None;
        clock.store(3_000_000, Ordering::Relaxed);
        writer.maybe_promote().unwrap();
        writer.wait().unwrap();

        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();

        let DataBatch::Quote(rows) = catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::QuoteTick))
            .unwrap()
        else {
            panic!("expected quotes")
        };

        let open_error =
            "Unknown Parquet catalog param 'compression': this catalog takes no params";
        assert_eq!(first_error.to_string(), open_error);
        assert_eq!(second_error.to_string(), open_error);
        assert_eq!(sealed_first_interval, 1);
        assert_eq!(sealed_second_interval, 2);
        assert_eq!(rows.as_ref(), &quotes[..4]);
    }

    // Adapters stamp every row decoded from one venue message with one `ts_init` and stage each
    // row on its own, so a promotion can fall between two rows sharing it.
    fn interval_writer(root: &Path) -> (ParquetWriter, Arc<AtomicU64>) {
        interval_writer_with(root, |_| {})
    }

    fn interval_writer_with(
        root: &Path,
        configure: impl FnOnce(&mut WriterConnectConfig),
    ) -> (ParquetWriter, Arc<AtomicU64>) {
        let staging = root.join("live").join("run-shared");
        let catalog = CatalogConnectConfig::new(root.to_string_lossy(), None);
        let mut config = WriterConnectConfig::new(staging.to_string_lossy(), Some(catalog));
        config.promotion_interval_ms = Some(1);
        configure(&mut config);
        let clock = Arc::new(AtomicU64::new(0));
        let writer = ParquetWriter::new(&config, WriterClock::Test(Arc::clone(&clock))).unwrap();
        (writer, clock)
    }

    // Each tick is the next due interval, promoted by a flush
    fn promotion_tick(writer: &mut ParquetWriter, clock: &AtomicU64) {
        clock.fetch_add(1_000_000, Ordering::Relaxed);
        writer.flush().unwrap();
    }

    fn promoted_quotes(root: &Path) -> Vec<QuoteTick> {
        let mut catalog = ParquetDataCatalog::builder().uri(root).build().unwrap();

        let DataBatch::Quote(rows) = catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::QuoteTick))
            .unwrap()
        else {
            panic!("expected quotes")
        };

        rows.to_vec()
    }

    fn quote_at(ts_init: u64) -> QuoteTick {
        QuoteTick {
            ts_event: UnixNanos::from(ts_init - 4),
            ts_init: UnixNanos::from(ts_init),
            ..sample_quote()
        }
    }

    fn quote_sharing_ts_init(quote: QuoteTick) -> QuoteTick {
        QuoteTick {
            bid_price: Price::from("0.66"),
            ask_size: Quantity::from("13"),
            ..quote
        }
    }

    #[rstest]
    fn interval_promotion_keeps_rows_sharing_a_ts_init_together() {
        let directory = TempDir::new().unwrap();
        let (mut writer, clock) = interval_writer(directory.path());
        let earlier = quote_at(11);
        let first = quote_at(23);
        let second = quote_sharing_ts_init(first);
        let later = quote_at(29);

        writer.write_data(Data::Quote(earlier)).unwrap();
        writer.write_data(Data::Quote(first)).unwrap();
        promotion_tick(&mut writer, &clock);
        let promoted_at_first_tick = promoted_quotes(directory.path());
        writer.write_data(Data::Quote(second)).unwrap();
        promotion_tick(&mut writer, &clock);
        writer.write_data(Data::Quote(later)).unwrap();
        promotion_tick(&mut writer, &clock);
        let promoted_after_a_later_row = promoted_quotes(directory.path());
        writer.close().unwrap();

        assert_eq!(promoted_at_first_tick, [earlier]);
        assert_eq!(promoted_after_a_later_row, [earlier, first, second]);
        assert_eq!(
            promoted_quotes(directory.path()),
            [earlier, first, second, later]
        );
    }

    #[rstest]
    fn interval_promotion_holds_the_newest_ts_init_until_a_later_row() {
        let directory = TempDir::new().unwrap();
        let (mut writer, clock) = interval_writer(directory.path());
        let newest = quote_at(23);

        writer.write_data(Data::Quote(newest)).unwrap();
        promotion_tick(&mut writer, &clock);
        promotion_tick(&mut writer, &clock);
        let promoted_without_a_later_row = promoted_quotes(directory.path());
        writer.write_data(Data::Quote(quote_at(29))).unwrap();
        promotion_tick(&mut writer, &clock);
        let promoted_after_a_later_row = promoted_quotes(directory.path());
        drop(writer);

        assert_eq!(promoted_without_a_later_row, []);
        assert_eq!(promoted_after_a_later_row, [newest]);
    }

    // With `use_ts_event_for_ts_init` the catalog orders rows by `ts_event`, which rows staged
    // under different `ts_init` values can share.
    #[rstest]
    fn ts_event_promotion_keeps_rows_sharing_a_ts_event_together() {
        let directory = TempDir::new().unwrap();

        let (mut writer, clock) = interval_writer_with(directory.path(), |config| {
            config.use_ts_event_for_ts_init = true;
        });

        let first = quote_at(23);

        let second = QuoteTick {
            bid_price: Price::from("0.66"),
            ts_init: UnixNanos::from(24),
            ..first
        };

        writer.write_data(Data::Quote(first)).unwrap();
        writer.write_data(Data::Quote(second)).unwrap();
        promotion_tick(&mut writer, &clock);
        let promoted_at_the_tick = promoted_quotes(directory.path());
        let closed = writer.close().map_err(|e| e.to_string());

        let at_ts_event = |quote: QuoteTick| QuoteTick {
            ts_init: quote.ts_event,
            ..quote
        };

        assert_eq!(
            promoted_at_the_tick,
            [at_ts_event(first), at_ts_event(second)]
        );
        assert_eq!(closed, Ok(()));
    }

    // Without interval promotion only close seals files, so no rows are held back before it
    #[rstest]
    #[case::unset(None)]
    #[case::zero(Some(0))]
    fn promotion_without_an_interval_seals_nothing_before_close(
        #[case] promotion_interval_ms: Option<u64>,
    ) {
        let cap = crate::catalog::session::DEFAULT_DATA_BATCH_CHUNK_SIZE;
        let directory = TempDir::new().unwrap();

        let (mut writer, _) = interval_writer_with(directory.path(), |config| {
            config.promotion_interval_ms = promotion_interval_ms;
        });

        let staged_quotes = directory
            .path()
            .join("live")
            .join("run-shared")
            .join("quotes");

        writer.write_data(Data::Quote(quote_at(11))).unwrap();
        writer
            .write_batch(vec![Data::Quote(quote_at(23)); cap])
            .unwrap();
        let sealed_before_close = fs::read_dir(&staged_quotes)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".feather"))
            .collect::<Vec<_>>();
        writer.close().unwrap();

        assert_eq!(sealed_before_close, Vec::<String>::new());
        assert_eq!(promoted_quotes(directory.path()).len(), cap + 1);
    }

    // Copies the staging and catalog files as a crash leaves them, with open files unsealed
    #[cfg(unix)]
    fn copy_directory(from: &Path, to: &Path) {
        fs::create_dir_all(to).unwrap();

        for entry in fs::read_dir(from).unwrap().flatten() {
            let target = to.join(entry.file_name());

            if entry.file_type().unwrap().is_dir() {
                copy_directory(&entry.path(), &target);
            } else {
                fs::copy(entry.path(), target).unwrap();
            }
        }
    }

    #[rstest]
    #[cfg(unix)]
    fn interval_tick_persists_a_quiet_streams_latest_group() {
        let directory = TempDir::new().unwrap();
        let snapshot = TempDir::new().unwrap();

        let (mut writer, clock) = interval_writer_with(directory.path(), |config| {
            config.flush_interval_ms = Some(0);
        });

        let newest = quote_at(23);
        writer.write_data(Data::Quote(newest)).unwrap();

        clock.fetch_add(1_000_000, Ordering::Relaxed);
        writer.maybe_promote().unwrap();
        let completed = writer.wait().unwrap();
        copy_directory(directory.path(), snapshot.path());
        drop(writer);

        let (mut restarted, _) = interval_writer(snapshot.path());
        restarted.close().unwrap();

        assert!(completed.is_empty());
        assert_eq!(promoted_quotes(snapshot.path()), [newest]);
    }

    // Windows locks block reads of the open files, so only Unix copies them
    #[rstest]
    #[cfg(unix)]
    #[case::after_promotion(None)]
    #[case::during_promotion(Some(
        "Unknown Parquet catalog param 'compression': this catalog takes no params"
    ))]
    fn crash_with_the_newest_ts_init_staged_keeps_every_row_once(
        #[case] promotion_error: Option<&str>,
    ) {
        let directory = TempDir::new().unwrap();
        let snapshot = TempDir::new().unwrap();
        let (mut writer, clock) = interval_writer(directory.path());
        let earlier = quote_at(11);
        let newest = quote_at(23);

        writer.write_data(Data::Quote(earlier)).unwrap();
        writer.write_data(Data::Quote(newest)).unwrap();

        // Any catalog open fails from here, after the promotion sealed its files
        if promotion_error.is_some() {
            writer.catalog.params = Some(Params::new(
                [("compression".to_string(), serde_json::json!(0))].into(),
            ));
        }

        clock.fetch_add(1_000_000, Ordering::Relaxed);
        let promotion = writer.flush();
        copy_directory(directory.path(), snapshot.path());
        drop(writer);

        // Replay identities name the run path, so the writer restarts on the crashed files in place
        fs::remove_dir_all(directory.path()).unwrap();
        copy_directory(snapshot.path(), directory.path());
        let (mut restarted, _) = interval_writer(directory.path());
        restarted.close().unwrap();

        assert_eq!(
            promotion.err().map(|e| e.to_string()).as_deref(),
            promotion_error
        );
        assert_eq!(promoted_quotes(directory.path()), [earlier, newest]);
    }

    #[rstest]
    fn parquet_streaming_funding_round_trip() {
        use nautilus_model::data::FundingRateUpdate;
        let directory = TempDir::new().unwrap();

        let config = WriterConnectConfig::new(
            directory
                .path()
                .join("backtest/run-funding")
                .to_string_lossy(),
            Some(local_catalog(&directory)),
        );
        let mut sink =
            parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
                .unwrap();

        let funding = FundingRateUpdate::new(
            InstrumentId::from("AUD/USD.SIM"),
            "0.0012".parse().unwrap(),
            Some(480),
            Some(789.into()),
            123.into(),
            456.into(),
        );
        assert!(sink.write_any(&funding).unwrap());
        sink.close().unwrap();
        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();
        let rows = catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::FundingRateUpdate))
            .unwrap();

        let DataBatch::FundingRate(rows) = rows else {
            panic!("expected funding rates")
        };

        assert_eq!(rows.as_ref(), &[funding]);
    }

    #[rstest]
    fn parquet_streaming_write_error_reaches_flush() {
        let directory = TempDir::new().unwrap();

        let config = WriterConnectConfig::new(
            directory
                .path()
                .join("backtest/run-error")
                .to_string_lossy(),
            Some(local_catalog(&directory)),
        );
        let mut sink =
            parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
                .unwrap();
        let mut quote = sample_quote();
        quote.bid_price = ERROR_PRICE;
        let write_error = sink.write_any(&quote).unwrap_err().to_string();
        let flush_error = sink.flush().unwrap_err().to_string();
        assert_eq!(flush_error, write_error);
    }

    #[rstest]
    fn parquet_streaming_instrument_promotes() {
        use nautilus_model::instruments::{InstrumentAny, stubs::audusd_sim};
        let directory = TempDir::new().unwrap();

        let config = WriterConnectConfig::new(
            directory
                .path()
                .join("backtest/run-instrument")
                .to_string_lossy(),
            Some(local_catalog(&directory)),
        );
        let mut sink =
            parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
                .unwrap();
        let instrument = InstrumentAny::CurrencyPair(audusd_sim());
        assert!(sink.write_any(&instrument).unwrap());
        sink.close().unwrap();
        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();
        let rows = catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::Instrument))
            .unwrap();

        let DataBatch::Instrument(rows) = rows else {
            panic!("expected instruments")
        };

        assert_eq!(rows.as_ref(), &[instrument]);
    }

    #[rstest]
    fn parquet_promotion_preserves_every_record_family(#[values(false, true)] automatic: bool) {
        use nautilus_core::UUID4;
        use nautilus_model::{
            data::InstrumentClose,
            enums::{
                InstrumentCloseType, LiquiditySide, OrderSide, OrderStatus, OrderType,
                PositionAdjustmentType, PositionSide, TimeInForce,
            },
            events::{
                OrderAccepted, OrderCancelDenied, OrderCancelRejected, OrderCanceled, OrderDenied,
                OrderEmulated, OrderExpired, OrderInitialized, OrderModifyDenied,
                OrderModifyRejected, OrderPendingCancel, OrderPendingUpdate, OrderRejected,
                OrderReleased, OrderSnapshot, OrderSubmitted, OrderTriggered, OrderUpdated,
                PositionAdjusted, PositionChanged, PositionClosed, PositionOpened,
                PositionSnapshot,
                account::stubs::cash_account_state,
                order::spec::{OrderFillVoidedSpec, OrderFilledSpec},
            },
            identifiers::{
                AccountId, ClientId, ClientOrderId, PositionId, TradeId, Venue, VenueOrderId,
            },
            instruments::{InstrumentAny, stubs::audusd_sim},
            orders::OrderTestBuilder,
            position::Position,
            reports::{
                ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport,
                mass_status::OptionDelivery,
            },
            stubs::TestDefault,
            types::Money,
        };
        use strum::IntoEnumIterator;
        let mut families = ahash::AHashSet::new();
        macro_rules! promote {
            ($record:expr) => {
                families.insert(assert_record_promotion($record, automatic));
            };
        }

        promote!(cash_account_state());
        promote!(OrderInitialized::test_default());
        promote!(OrderDenied::test_default());
        promote!(OrderEmulated::test_default());
        promote!(OrderSubmitted::test_default());
        promote!(OrderAccepted::test_default());
        promote!(OrderRejected::test_default());
        promote!(OrderPendingCancel::test_default());
        promote!(OrderCanceled::test_default());
        let mut cancel_denied = OrderCancelDenied::test_default();
        cancel_denied.causation_id = Some(UUID4::new());
        promote!(cancel_denied);
        promote!(OrderCancelRejected::test_default());
        promote!(OrderExpired::test_default());
        promote!(OrderTriggered::test_default());
        promote!(OrderPendingUpdate::test_default());
        promote!(OrderReleased::test_default());
        let mut modify_denied = OrderModifyDenied::test_default();
        modify_denied.causation_id = Some(UUID4::new());
        promote!(modify_denied);
        promote!(OrderModifyRejected::test_default());
        promote!(OrderUpdated::test_default());
        promote!(OrderFillVoidedSpec::builder().is_reopened(true).build());
        let id = InstrumentId::from("AUD/USD.SIM");
        let fill = OrderFilledSpec::builder()
            .instrument_id(id)
            .position_id(PositionId::from("P-009"))
            .last_px(Price::from("1.23456"))
            .last_qty(Quantity::from("1234"))
            .ts_event(11.into())
            .ts_init(13.into())
            .build();
        promote!(fill.clone());
        let mut position = Position::new(&InstrumentAny::CurrencyPair(audusd_sim()), fill.clone());
        promote!(PositionOpened::create(
            &position,
            &fill,
            UUID4::default(),
            17.into()
        ));
        promote!(PositionChanged::create(
            &position,
            &fill,
            UUID4::default(),
            19.into()
        ));
        promote!(PositionAdjusted::new(
            fill.trader_id,
            fill.strategy_id,
            id,
            position.id,
            fill.account_id,
            PositionAdjustmentType::Funding,
            None,
            Some(Money::from("1.23 USD")),
            Some("funding".into()),
            UUID4::default(),
            23.into(),
            29.into()
        ));
        promote!(PositionSnapshot::from(
            &position,
            Some(Money::from("4.56 USD"))
        ));
        let closing = OrderFilledSpec::builder()
            .instrument_id(id)
            .position_id(position.id)
            .order_side(OrderSide::Sell)
            .last_px(Price::from("1.34567"))
            .last_qty(fill.last_qty)
            .trade_id(TradeId::from("T-011"))
            .ts_event(31.into())
            .ts_init(37.into())
            .build();
        position.apply(&closing);
        promote!(PositionClosed::create(
            &position,
            &closing,
            UUID4::default(),
            41.into()
        ));
        promote!(OrderSnapshot::from(
            OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(id)
                .price(Price::from("1.45678"))
                .quantity(Quantity::from("5678"))
                .build()
        ));

        let order = OrderStatusReport::new(
            AccountId::from("SIM-007"),
            id,
            Some(ClientOrderId::from("O-013")),
            VenueOrderId::from("V-017"),
            Some(OrderSide::Buy),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::PartiallyFilled,
            Quantity::from("123"),
            Quantity::from("45"),
            43.into(),
            47.into(),
            53.into(),
            None,
        );

        let report_fill = FillReport::new(
            AccountId::from("SIM-007"),
            id,
            VenueOrderId::from("V-017"),
            TradeId::from("T-019"),
            OrderSide::Buy,
            Quantity::from("45"),
            Price::from("1.56789"),
            Money::from("2.34 USD"),
            LiquiditySide::Maker,
            Some(ClientOrderId::from("O-013")),
            Some(PositionId::from("P-023")),
            59.into(),
            61.into(),
            None,
        );

        let report_position = PositionStatusReport::new(
            AccountId::from("SIM-007"),
            id,
            PositionSide::Long,
            Quantity::from("789"),
            67.into(),
            71.into(),
            None,
            Some(PositionId::from("P-023")),
            Some(rust_decimal::Decimal::new(16789, 4)),
        );

        let mut mass = ExecutionMassStatus::new(
            ClientId::from("CLIENT-029"),
            AccountId::from("SIM-007"),
            Venue::from("SIM"),
            73.into(),
            None,
        );
        mass.add_order_reports(vec![order.clone()]);
        mass.add_fill_reports(vec![report_fill.clone()]);
        mass.add_position_reports(vec![report_position.clone()]);
        promote!(mass.clone());
        mass.add_fill_reports(vec![FillReport {
            trade_id: TradeId::from("T-079"),
            last_px: Price::from("0.25000"),
            commission: Money::from("0.83 USD"),
            is_settlement: true,
            ..report_fill
        }]);
        mass.set_option_deliveries(vec![OptionDelivery {
            close: InstrumentClose::new(
                InstrumentId::from("AUDUSD-C.SIM"),
                Price::from("0.0215"),
                InstrumentCloseType::ContractExpired,
                89.into(),
                97.into(),
            ),
            signed_qty: rust_decimal::Decimal::new(-101, 1),
        }]);
        mass.set_report_window(Some(103.into()), false);
        promote!(order);
        promote!(report_fill);
        promote!(report_position);
        promote!(mass);

        let expected = NautilusRecordType::iter()
            .filter(|family| {
                #[cfg(feature = "defi")]
                if *family == NautilusRecordType::Defi {
                    return false;
                }

                let _ = family;
                true
            })
            .collect::<ahash::AHashSet<_>>();

        assert_eq!(families, expected);
    }

    #[rstest]
    fn parquet_promotion_preserves_calculated_greeks_as_custom_data(
        #[values(false, true)] automatic: bool,
        #[values(false, true)] portfolio: bool,
    ) {
        use nautilus_model::data::{
            CustomData, DataType,
            greeks::{GreeksData, OptionGreekValues, PortfolioGreeks},
        };

        let greeks = GreeksData::new(
            "ESZ26 C7000.XCME".parse().unwrap(),
            false,
            7000.5,
            20_261_218,
            68,
            0.186,
            50.0,
            -3.0,
            6950.25,
            0.0425,
            0.0125,
            0.175,
            12.5,
            98.75,
            OptionGreekValues {
                delta: 0.41,
                gamma: 0.0012,
                vega: 11.2,
                theta: -2.3,
                rho: 1.7,
            },
            0.62,
            11.into(),
            13.into(),
        );

        let mut second = greeks.clone();
        second.ts_init = 113.into();
        second.instrument_id = "ESZ26 P6900.XCME".parse().unwrap();

        let greeks = vec![greeks, second]
            .into_iter()
            .map(|value| {
                let data_type =
                    DataType::new("GreeksData", None, Some(value.instrument_id.to_string()));
                CustomData::new(Arc::new(value), data_type)
            })
            .collect::<Vec<_>>();

        let portfolio_value = PortfolioGreeks {
            pnl: -125.5,
            price: 4310.25,
            greeks: OptionGreekValues {
                delta: 0.83,
                gamma: 0.004,
                vega: 45.5,
                theta: -12.25,
                rho: 3.75,
            },
            ts_event: 19.into(),
            ts_init: 17.into(),
        };

        let mut second = portfolio_value.clone();
        second.ts_init = 117.into();
        let portfolios = vec![portfolio_value, second]
            .into_iter()
            .map(|value| CustomData::from_arc(Arc::new(value)))
            .collect::<Vec<_>>();

        let expected = if portfolio { portfolios } else { greeks };

        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest/run-greeks-custom");
        let mut config =
            WriterConnectConfig::new(staging.to_string_lossy(), Some(local_catalog(&directory)));
        config.promote_on_close = automatic;
        let mut sink =
            parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
                .unwrap();

        for custom in &expected {
            assert!(sink.write_any(custom.data.as_any()).unwrap());
        }

        sink.close().unwrap();

        let data_type = NautilusDataType::Custom {
            type_name: expected[0].data_type.type_name().to_string(),
        };

        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();

        if !automatic {
            catalog
                .convert_stream_to_data(
                    "run-greeks-custom",
                    &data_type.clone().into(),
                    Environment::Backtest,
                    None,
                    false,
                )
                .unwrap();
        }

        let DataBatch::Custom(actual) = catalog.query_batch(&CatalogQuery::new(data_type)).unwrap()
        else {
            panic!("expected custom data")
        };

        assert_eq!(actual.as_ref(), expected.as_slice());
    }

    fn assert_record_promotion<T>(record: T, automatic: bool) -> NautilusRecordType
    where
        T: std::any::Any
            + serde::Serialize
            + serde::de::DeserializeOwned
            + EncodeToRecordBatch
            + DecodeTypedFromRecordBatch,
    {
        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest/run-record");
        let mut config =
            WriterConnectConfig::new(staging.to_string_lossy(), Some(local_catalog(&directory)));
        config.promote_on_close = automatic;
        let mut sink =
            parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
                .unwrap();
        let mut second = serde_json::to_value(&record).unwrap();
        second["ts_init"] = serde_json::json!(second["ts_init"].as_u64().unwrap() + 101);
        let second: T = serde_json::from_value(second).unwrap();
        assert!(sink.write_any(&record).unwrap());
        assert!(sink.write_any(&second).unwrap());
        sink.close().unwrap();
        let record_type = T::get_schema(None).metadata()["type_name"]
            .parse::<NautilusRecordType>()
            .unwrap();
        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();

        if !automatic {
            catalog
                .convert_stream_to_data(
                    "run-record",
                    &record_type.into(),
                    Environment::Backtest,
                    None,
                    false,
                )
                .unwrap();
        }

        let batches = catalog
            .query_record_batches(&record_type.into(), None, None, None, None, true)
            .unwrap();

        let actual = batches
            .into_iter()
            .flat_map(|batch| {
                let schema = batch.schema();
                T::decode_typed_batch(&schema.metadata().into(), batch).unwrap()
            })
            .map(|record| serde_json::to_value(record).unwrap())
            .collect::<Vec<_>>();

        assert_eq!(
            actual,
            vec![
                serde_json::to_value(record).unwrap(),
                serde_json::to_value(second).unwrap()
            ]
        );
        record_type
    }

    #[rstest]
    fn parquet_streaming_voided_fill_promotes() {
        use nautilus_model::events::{OrderFillVoided, order::spec::OrderFillVoidedSpec};
        use nautilus_serialization::arrow::DecodeTypedFromRecordBatch;
        let directory = TempDir::new().unwrap();

        let config = WriterConnectConfig::new(
            directory.path().join("backtest/run-void").to_string_lossy(),
            Some(local_catalog(&directory)),
        );
        let mut sink =
            parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
                .unwrap();
        let event = OrderFillVoidedSpec::builder().is_reopened(true).build();
        assert!(sink.write_any(&event).unwrap());
        sink.close().unwrap();
        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();
        let batches = catalog
            .query_record_batches(
                &NautilusRecordType::OrderFillVoided.into(),
                None,
                None,
                None,
                None,
                true,
            )
            .unwrap();
        let mut rows = Vec::new();
        for batch in batches {
            rows.extend(
                OrderFillVoided::decode_typed_batch(&batch.schema().metadata().into(), batch)
                    .unwrap(),
            );
        }

        assert_eq!(rows, vec![event]);
    }

    #[rstest]
    fn parquet_promotion_preserves_clear_source_order(
        #[values(false, true)] automatic: bool,
        #[values(false, true)] batched: bool,
        #[values(false, true)] undefined_price: bool,
    ) {
        use nautilus_model::{
            data::{BookOrder, OrderBookDelta},
            enums::{BookAction, OrderSide, RecordFlag},
            types::PRICE_UNDEF,
        };
        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest/run-clear");
        let mut config =
            WriterConnectConfig::new(staging.to_string_lossy(), Some(local_catalog(&directory)));
        config.promote_on_close = automatic;
        let mut sink =
            parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
                .unwrap();
        let id = InstrumentId::from("AUD/USD.SIM");
        let ts = UnixNanos::from(1_700_000_000_000_000_123);
        let mut clear = OrderBookDelta::clear(id, 7, ts, ts);
        if undefined_price {
            clear.order.price = Price::from_raw(PRICE_UNDEF, 0);
        }

        let add = OrderBookDelta::new(
            id,
            BookAction::Add,
            BookOrder::new(
                OrderSide::Buy,
                Price::from("1.23456"),
                Quantity::from("7.890"),
                19,
            ),
            RecordFlag::F_LAST as u8 | RecordFlag::F_SNAPSHOT as u8,
            7,
            ts,
            ts,
        );
        let mut second_add = add;
        second_add.order.order_id = 29;
        second_add.order.price = Price::from("1.34567");
        second_add.order.size = Quantity::from("8.901");
        let rows = vec![clear, add, clear, second_add];
        if batched {
            sink.write_batch(rows.iter().copied().map(Data::BookDelta).collect())
                .unwrap();
        } else {
            for row in &rows {
                sink.write_data(Data::BookDelta(*row)).unwrap();
            }
        }

        sink.close().unwrap();
        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();
        let storage = create_storage_backend_from_path(staging.to_str().unwrap(), None).unwrap();
        let staged = block_on_nautilus_with(|| storage.list_files("", Some(".feather"))).unwrap();
        let mut originals = Vec::new();

        for path in &staged {
            let bytes = block_on_nautilus_with(|| async {
                storage
                    .object_store
                    .get(&object_store::path::Path::from(path.as_str()))
                    .await
                    .unwrap()
                    .bytes()
                    .await
                    .unwrap()
            });

            originals.push(bytes);
        }

        if !automatic {
            catalog
                .convert_stream_to_data(
                    "run-clear",
                    &NautilusDataType::OrderBookDelta.into(),
                    Environment::Backtest,
                    None,
                    false,
                )
                .unwrap();
        }

        let actual = catalog.query::<OrderBookDelta>().execute().unwrap();
        assert_eq!(actual.len(), rows.len());

        for (actual, expected) in actual.iter().zip(&rows) {
            assert_eq!(actual.instrument_id, expected.instrument_id);
            assert_eq!(actual.action, expected.action);
            assert_eq!(actual.order.side, expected.order.side);
            assert_eq!(actual.order.price.raw(), expected.order.price.raw());

            let price_precision = if expected.order.price.is_undefined() {
                0
            } else {
                5
            };

            assert_eq!(actual.order.price.precision, price_precision);
            assert_eq!(
                actual.order.size.as_decimal(),
                expected.order.size.as_decimal()
            );
            assert_eq!(actual.order.size.precision, 3);
            assert_eq!(actual.order.order_id, expected.order.order_id);
            assert_eq!(actual.flags, expected.flags);
            assert_eq!(actual.sequence, expected.sequence);
            assert_eq!(actual.ts_event, expected.ts_event);
            assert_eq!(actual.ts_init, expected.ts_init);
        }

        for (path, original) in staged.iter().zip(originals) {
            let bytes = block_on_nautilus_with(|| async {
                storage
                    .object_store
                    .get(&object_store::path::Path::from(path.as_str()))
                    .await
                    .unwrap()
                    .bytes()
                    .await
                    .unwrap()
            });

            assert_eq!(bytes, original);
        }

        assert_eq!(staged.len(), 1);
    }

    #[rstest]
    #[case::manual(false, false)]
    #[case::automatic_retained(true, false)]
    #[case::automatic_delete(true, true)]
    fn parquet_failed_clear_promotion_preserves_source(
        #[case] automatic: bool,
        #[case] delete_source: bool,
        #[values(false, true)] batched: bool,
    ) {
        use nautilus_model::{
            data::{BookOrder, OrderBookDelta},
            enums::{BookAction, OrderSide, RecordFlag},
        };
        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest/run-invalid-clear");
        let clock = WriterClock::Test(Arc::new(AtomicU64::new(0)));

        let mut writer = FeatherWriter::new(
            staging.clone(),
            clock.clone(),
            RotationConfig::NoRotation,
            None,
            None,
        );
        let id = InstrumentId::from("AUD/USD.SIM");
        let ts = UnixNanos::from(23);
        let mut clear = OrderBookDelta::clear(id, 7, ts, ts);
        clear.order.price = Price::from("1");

        let add = OrderBookDelta::new(
            id,
            BookAction::Add,
            BookOrder::new(
                OrderSide::Buy,
                Price::from("1.23456"),
                Quantity::from("7.890"),
                19,
            ),
            RecordFlag::F_LAST as u8,
            7,
            ts,
            ts,
        );

        if batched {
            writer.write_batch(vec![clear, add]).unwrap();
        } else {
            writer.write(clear).unwrap();
            writer.write(add).unwrap();
        }

        writer.close().unwrap();
        let source = staging.join("order_book_deltas/order_book_deltas_0.feather");
        let original = fs::read(&source).unwrap();
        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();

        let failure = if automatic {
            let mut config = WriterConnectConfig::new(
                staging.to_string_lossy(),
                Some(local_catalog(&directory)),
            );
            config.delete_feather_after_promotion = delete_source;
            let mut sink = parquet_writer_factory(&config, clock).unwrap();
            sink.close().unwrap_err()
        } else {
            catalog
                .convert_stream_to_data(
                    "run-invalid-clear",
                    &NautilusDataType::OrderBookDelta.into(),
                    Environment::Backtest,
                    None,
                    false,
                )
                .unwrap_err()
        };

        assert!(
            format!("{failure:#}").contains(
                "cannot relabel precision metadata for a promotion group that contains decimal values"
            ),
            "{failure:#}"
        );
        assert_eq!(fs::read(source).unwrap(), original);
        assert_eq!(
            catalog
                .query_files(&NautilusDataType::OrderBookDelta.into(), None, None, None)
                .unwrap(),
            Vec::<String>::new()
        );
    }

    #[rstest]
    #[case(true)]
    #[case(false)]
    fn parquet_promotion_unifies_empty_and_populated_depth(#[case] automatic: bool) {
        use nautilus_model::{
            data::{BookOrder, OrderBookDepth},
            enums::OrderSide,
        };
        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest/run-depth-ties");
        let mut config =
            WriterConnectConfig::new(staging.to_string_lossy(), Some(local_catalog(&directory)));
        config.delete_feather_after_promotion = true;
        config.promote_on_close = automatic;
        let mut sink =
            parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
                .unwrap();
        let id = InstrumentId::from("AUD/USD.SIM");
        let empty =
            OrderBookDepth::new(id, vec![], vec![], vec![], vec![], 1, 2, 3.into(), 4.into());
        let order = BookOrder::new(
            OrderSide::Buy,
            Price::from("1.23"),
            Quantity::from("4.5"),
            6,
        );
        let populated = OrderBookDepth::new(
            id,
            vec![order],
            vec![],
            vec![7],
            vec![],
            8,
            9,
            3.into(),
            4.into(),
        );
        sink.write_any(&empty).unwrap();
        sink.write_any(&populated).unwrap();
        sink.close().unwrap();

        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();

        if !automatic {
            catalog
                .convert_stream_to_data(
                    "run-depth-ties",
                    &NautilusDataType::OrderBookDepth.into(),
                    Environment::Backtest,
                    None,
                    false,
                )
                .unwrap();
        }

        let batch = catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::OrderBookDepth))
            .unwrap();
        let DataBatch::BookDepth(rows) = batch else {
            panic!("expected order book depth");
        };
        let mut rows = rows.as_ref().to_vec();
        rows.sort_by_key(|depth| depth.sequence);
        assert_eq!(rows, vec![empty, populated]);

        let storage = create_storage_backend_from_path(staging.to_str().unwrap(), None).unwrap();
        let staged = block_on_nautilus_with(|| storage.list_files("", Some(".feather"))).unwrap();
        assert_eq!(staged.len(), usize::from(!automatic));
    }

    #[rstest]
    fn parquet_promotion_preserves_clear_snapshots(
        #[values(false, true)] automatic: bool,
        #[values(false, true)] batch_write: bool,
    ) {
        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest").join("run-clear");
        let mut config =
            WriterConnectConfig::new(staging.to_string_lossy(), Some(local_catalog(&directory)));
        config.promote_on_close = automatic;
        let mut sink =
            parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
                .unwrap();
        let id = InstrumentId::from("AUD/USD.SIM");
        let mut deltas = Vec::new();
        for (sequence, timestamp, price, size) in [
            (41, 100, "1.23", "4.500"),
            (42, 200, "1.24", "6.700"),
            (43, 300, "1.2345", "8.90000"),
        ] {
            deltas.push(OrderBookDelta::clear(
                id,
                sequence,
                (timestamp - 1).into(),
                timestamp.into(),
            ));

            for (side, order_id, flags) in [
                (OrderSide::Buy, 71, RecordFlag::F_SNAPSHOT as u8),
                (
                    OrderSide::Sell,
                    72,
                    RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8,
                ),
            ] {
                deltas.push(OrderBookDelta::new(
                    id,
                    BookAction::Add,
                    BookOrder::new(side, Price::from(price), Quantity::from(size), order_id),
                    flags,
                    sequence,
                    (timestamp - 1).into(),
                    timestamp.into(),
                ));
            }
        }

        deltas.push(OrderBookDelta::clear(id, 44, 399.into(), 400.into()));
        if batch_write {
            sink.write_batch(deltas.iter().copied().map(Data::from).collect())
                .unwrap();
        } else {
            for delta in &deltas {
                sink.write_data(Data::BookDelta(*delta)).unwrap();
            }
        }

        sink.close().unwrap();
        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();

        if !automatic {
            catalog
                .convert_stream_to_data(
                    "run-clear",
                    &NautilusDataType::OrderBookDelta.into(),
                    Environment::Backtest,
                    None,
                    false,
                )
                .unwrap();
        }

        let batch = catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::OrderBookDelta))
            .unwrap();

        let DataBatch::BookDelta(rows) = batch else {
            panic!("expected order book deltas");
        };

        assert_eq!(rows.len(), deltas.len());

        for (actual, expected) in rows.as_ref().iter().zip(&deltas) {
            let (price_precision, size_precision) = if expected.sequence < 43 {
                (2, 3)
            } else {
                (4, 5)
            };

            assert_eq!(actual.instrument_id, expected.instrument_id);
            assert_eq!(actual.action, expected.action);
            assert_eq!(actual.order.side, expected.order.side);
            assert_eq!(actual.order.price.raw(), expected.order.price.raw());
            assert_eq!(actual.order.price.precision, price_precision);
            assert_eq!(actual.order.size.raw(), expected.order.size.raw());
            assert_eq!(actual.order.size.precision, size_precision);
            assert_eq!(actual.order.order_id, expected.order.order_id);
            assert_eq!(actual.flags, expected.flags);
            assert_eq!(actual.sequence, expected.sequence);
            assert_eq!(actual.ts_event, expected.ts_event);
            assert_eq!(actual.ts_init, expected.ts_init);
        }
    }

    #[rstest]
    #[case::real_add(BookAction::Add, Some(OrderSide::Buy), "1", "2", 0)]
    #[case::clear_side(BookAction::Clear, Some(OrderSide::Buy), "0", "0", 0)]
    #[case::clear_price(BookAction::Clear, None, "1", "0", 0)]
    #[case::clear_size(BookAction::Clear, None, "0", "1", 0)]
    #[case::clear_order_id(BookAction::Clear, None, "0", "0", 1)]
    fn parquet_promotion_rejects_noncanonical_zero_precision_orders(
        #[case] action: BookAction,
        #[case] side: Option<OrderSide>,
        #[case] price: &str,
        #[case] size: &str,
        #[case] order_id: u64,
        #[values(false, true)] automatic: bool,
    ) {
        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest").join("run-clear-invalid");
        let mut config =
            WriterConnectConfig::new(staging.to_string_lossy(), Some(local_catalog(&directory)));
        config.promote_on_close = automatic;
        let mut sink =
            parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
                .unwrap();
        let id = InstrumentId::from("AUD/USD.SIM");
        let deltas = vec![
            OrderBookDelta::clear(id, 41, 99.into(), 100.into()),
            OrderBookDelta::new(
                id,
                action,
                BookOrder {
                    side,
                    price: Price::from(price),
                    size: Quantity::from(size),
                    order_id,
                },
                0,
                41,
                99.into(),
                100.into(),
            ),
            OrderBookDelta::new(
                id,
                BookAction::Add,
                BookOrder::new(
                    OrderSide::Sell,
                    Price::from("1.23"),
                    Quantity::from("4.500"),
                    72,
                ),
                RecordFlag::F_LAST as u8,
                41,
                99.into(),
                100.into(),
            ),
        ];
        sink.write_batch(deltas.into_iter().map(Data::from).collect())
            .unwrap();
        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();

        let error = if automatic {
            sink.close().unwrap_err()
        } else {
            sink.close().unwrap();
            catalog
                .convert_stream_to_data(
                    "run-clear-invalid",
                    &NautilusDataType::OrderBookDelta.into(),
                    Environment::Backtest,
                    None,
                    false,
                )
                .unwrap_err()
        };

        assert!(error.to_string().contains(
            "cannot relabel precision metadata for a promotion group that contains decimal values"
        ));
        assert!(
            catalog
                .query_files(&NautilusDataType::OrderBookDelta.into(), None, None, None)
                .unwrap()
                .is_empty()
        );
    }

    #[rstest]
    fn parquet_manual_conversion_promotes_custom_data() {
        use nautilus_model::data::{CustomData, DataType};
        use nautilus_serialization::ensure_custom_data_registered;

        ensure_custom_data_registered::<RustTestHashMapCustomData>();

        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest").join("run-custom");
        let mut config =
            WriterConnectConfig::new(staging.to_string_lossy(), Some(local_catalog(&directory)));
        config.promote_on_close = false;
        let mut sink =
            parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
                .unwrap();

        let data_type = DataType::new("RustTestHashMapCustomData", None, None);
        let records = [
            sample_custom_data("first", "AUD/USD.SIM", "1.23456", 11),
            sample_custom_data("second", "BTCUSDT.BINANCE", "65432.10", 21),
        ];

        for record in &records {
            sink.write_data(Data::Custom(CustomData::new(
                Arc::new(record.clone()),
                data_type.clone(),
            )))
            .unwrap();
        }

        sink.close().unwrap();

        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();

        for _ in 0..2 {
            catalog
                .convert_stream_to_data(
                    "run-custom",
                    &NautilusDataType::Custom {
                        type_name: "RustTestHashMapCustomData".to_string(),
                    }
                    .into(),
                    Environment::Backtest,
                    None,
                    false,
                )
                .unwrap();
        }

        let expected: Vec<(Option<String>, RustTestHashMapCustomData)> = records
            .iter()
            .map(|record| (None, record.clone()))
            .collect();
        assert_eq!(query_custom_records(&mut catalog, None), expected);
    }

    #[rstest]
    fn parquet_manual_conversion_filters_custom_data_identifiers() {
        use nautilus_model::data::{CustomData, DataType};
        use nautilus_serialization::ensure_custom_data_registered;

        ensure_custom_data_registered::<RustTestHashMapCustomData>();

        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest").join("run-custom-ids");
        let mut config =
            WriterConnectConfig::new(staging.to_string_lossy(), Some(local_catalog(&directory)));
        config.promote_on_close = false;
        let mut sink =
            parquet_writer_factory(&config, WriterClock::Test(Arc::new(AtomicU64::new(0))))
                .unwrap();

        let audusd = "AUD/USD.SIM";
        let btcusdt = "BTCUSDT.BINANCE";
        let records = [
            (audusd, sample_custom_data("first", audusd, "1.23456", 11)),
            (audusd, sample_custom_data("second", audusd, "1.23457", 21)),
            (
                btcusdt,
                sample_custom_data("third", btcusdt, "65432.10", 31),
            ),
        ];

        for (identifier, record) in &records {
            let data_type = DataType::new(
                "RustTestHashMapCustomData",
                None,
                Some((*identifier).to_string()),
            );
            sink.write_data(Data::Custom(CustomData::new(
                Arc::new(record.clone()),
                data_type,
            )))
            .unwrap();
        }

        sink.close().unwrap();

        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();
        catalog
            .convert_stream_to_data(
                "run-custom-ids",
                &NautilusDataType::Custom {
                    type_name: "RustTestHashMapCustomData".to_string(),
                }
                .into(),
                Environment::Backtest,
                Some(&[audusd.to_string()]),
                false,
            )
            .unwrap();

        let expected_audusd: Vec<(Option<String>, RustTestHashMapCustomData)> = records
            .iter()
            .filter(|(identifier, _)| *identifier == audusd)
            .map(|(identifier, record)| (Some((*identifier).to_string()), record.clone()))
            .collect();
        assert_eq!(query_custom_records(&mut catalog, None), expected_audusd);

        // Catalog identifier directories are urisafe, so a scoped query pins that spelling and
        // proves the converted records landed under their own identifier rather than together.
        assert_eq!(
            query_custom_records(&mut catalog, Some(&["AUDUSD.SIM".to_string()])),
            expected_audusd,
        );

        catalog
            .convert_stream_to_data(
                "run-custom-ids",
                &NautilusDataType::Custom {
                    type_name: "RustTestHashMapCustomData".to_string(),
                }
                .into(),
                Environment::Backtest,
                None,
                false,
            )
            .unwrap();

        let expected_all: Vec<(Option<String>, RustTestHashMapCustomData)> = records
            .iter()
            .map(|(identifier, record)| (Some((*identifier).to_string()), record.clone()))
            .collect();
        assert_eq!(query_custom_records(&mut catalog, None), expected_all);
        let expected_btcusdt: Vec<(Option<String>, RustTestHashMapCustomData)> = records
            .iter()
            .filter(|(identifier, _)| *identifier == btcusdt)
            .map(|(identifier, record)| (Some((*identifier).to_string()), record.clone()))
            .collect();
        assert_eq!(
            query_custom_records(&mut catalog, Some(&[btcusdt.to_string()])),
            expected_btcusdt,
        );
    }

    fn sample_custom_data(
        name: &str,
        instrument_id: &str,
        price: &str,
        ts: u64,
    ) -> RustTestHashMapCustomData {
        RustTestHashMapCustomData {
            name: name.to_string(),
            prices: [(instrument_id.to_string(), Price::from(price))]
                .into_iter()
                .collect(),
            ts_event: UnixNanos::from(ts - 1),
            ts_init: UnixNanos::from(ts),
        }
    }

    fn query_custom_records(
        catalog: &mut ParquetDataCatalog,
        identifiers: Option<&[String]>,
    ) -> Vec<(Option<String>, RustTestHashMapCustomData)> {
        let loaded = catalog
            .query_custom_data_dynamic(
                "RustTestHashMapCustomData",
                identifiers,
                None,
                None,
                None,
                None,
                true,
            )
            .unwrap();
        let mut decoded = Vec::new();

        for data in &loaded {
            let Data::Custom(custom) = data else {
                panic!("expected custom data, found {data:?}")
            };

            assert_eq!(custom.data_type.type_name(), "RustTestHashMapCustomData");
            decoded.push((
                custom.data_type.identifier().map(ToString::to_string),
                custom
                    .data
                    .as_any()
                    .downcast_ref::<RustTestHashMapCustomData>()
                    .expect("expected RustTestHashMapCustomData")
                    .clone(),
            ));
        }

        decoded.sort_by_key(|(_, record)| record.ts_init);
        decoded
    }

    fn local_catalog(directory: &TempDir) -> CatalogConnectConfig {
        CatalogConnectConfig::new(directory.path().to_string_lossy(), None)
    }

    // Earlier per-instrument writers staged files in identifier directories
    fn stage_per_identifier_quote(staging: &Path) -> (QuoteTick, PathBuf) {
        let mut quote = sample_quote();
        quote.instrument_id = InstrumentId::from("CAFÉ.SIM");

        let mut writer = FeatherWriter::new(
            staging.to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::NoRotation,
            None,
            None,
        );
        writer.write(quote).unwrap();
        writer.close().unwrap();

        let identifier_directory = staging.join("quotes").join("CAFÉ.SIM");
        let staged_file = identifier_directory.join("quotes_0.feather");
        fs::create_dir(&identifier_directory).unwrap();
        fs::rename(
            staging.join("quotes").join("quotes_0.feather"),
            &staged_file,
        )
        .unwrap();

        (quote, staged_file)
    }

    fn sample_quote() -> QuoteTick {
        QuoteTick::new(
            InstrumentId::from("AUD/USD.SIM"),
            Price::from("0.65"),
            Price::from("0.67"),
            Quantity::from("11"),
            Quantity::from("17"),
            UnixNanos::from(19),
            UnixNanos::from(23),
        )
    }

    #[rstest]
    #[case::ascii("AUD/USD.SIM-1-MINUTE-LAST-EXTERNAL")]
    #[case::non_ascii("CAFÉ.SIM-1-MINUTE-LAST-EXTERNAL")]
    fn bar_replay_across_promotions_is_idempotent(
        #[case] bar_type: &str,
        #[values(false, true)] restart: bool,
        #[values(false, true)] replay_only: bool,
        #[values(false, true)] use_ts_event: bool,
    ) {
        let directory = TempDir::new().unwrap();

        let mut config = WriterConnectConfig::new(
            directory.path().join("live/run-bars").to_string_lossy(),
            Some(local_catalog(&directory)),
        );
        config.use_ts_event_for_ts_init = use_ts_event;
        config.delete_feather_after_promotion = true;
        config.promote_on_close = false;
        let clock = Arc::new(AtomicU64::new(1));
        let mut writer = ParquetWriter::new(&config, WriterClock::Test(clock.clone())).unwrap();

        let first = Bar {
            bar_type: BarType::from(bar_type),
            ..sample_bar()
        };

        writer.core.write_data(Data::Bar(first)).unwrap();
        assert_eq!(writer.promote_now().unwrap().len(), 1);

        if restart {
            drop(writer);
            writer = ParquetWriter::new(&config, WriterClock::Test(clock.clone())).unwrap();
        }

        clock.store(2, Ordering::Relaxed);

        let replay = Bar {
            ts_init: if use_ts_event {
                UnixNanos::from(63_000_000_000)
            } else {
                first.ts_init
            },
            ..first
        };

        let next = Bar {
            ts_event: UnixNanos::from(120_000_000_000),
            ts_init: UnixNanos::from(121_000_000_000),
            ..first
        };

        writer.core.write_data(Data::Bar(replay)).unwrap();
        if !replay_only {
            writer.core.write_data(Data::Bar(next)).unwrap();
        }

        let promoted = writer.promote_now().unwrap();
        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();

        let DataBatch::Bar(rows) = catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::Bar))
            .unwrap()
        else {
            panic!("expected bars")
        };

        let mut expected = vec![Bar {
            ts_init: if use_ts_event {
                first.ts_event
            } else {
                first.ts_init
            },
            ..first
        }];

        if !replay_only {
            expected.push(Bar {
                ts_init: if use_ts_event {
                    next.ts_event
                } else {
                    next.ts_init
                },
                ..next
            });
        }

        assert_eq!(promoted.len(), 1);
        assert_eq!(rows.as_ref(), expected.as_slice());
        assert_eq!(
            catalog
                .get_file_list_from_data_cls(&NautilusDataType::Bar.into())
                .unwrap()
                .len(),
            expected.len()
        );
        assert!(
            list_session_feather_files(&writer.source.storage, Environment::Live, "run-bars")
                .unwrap()
                .is_empty()
        );
    }

    #[rstest]
    #[case::open("open")]
    #[case::high("high")]
    #[case::low("low")]
    #[case::close("close")]
    #[case::volume("volume")]
    #[case::price_precision("price_precision")]
    #[case::size_precision("size_precision")]
    #[case::event_timestamp("ts_event")]
    #[case::init_timestamp("ts_init")]
    fn bar_replay_rejects_changed_values(#[case] field: &str) {
        let directory = TempDir::new().unwrap();

        let mut config = WriterConnectConfig::new(
            directory.path().join("live/run-conflict").to_string_lossy(),
            Some(local_catalog(&directory)),
        );
        config.use_ts_event_for_ts_init = !matches!(field, "ts_event" | "ts_init");
        config.delete_feather_after_promotion = true;
        config.promote_on_close = false;
        let clock = Arc::new(AtomicU64::new(1));
        let mut writer = ParquetWriter::new(&config, WriterClock::Test(clock.clone())).unwrap();
        let first = sample_bar();
        writer.core.write_data(Data::Bar(first)).unwrap();
        writer.promote_now().unwrap();
        clock.store(2, Ordering::Relaxed);
        let mut correction = first;
        match field {
            "open" => correction.open = Price::from("1.02"),
            "high" => correction.high = Price::from("1.06"),
            "low" => correction.low = Price::from("0.98"),
            "close" => correction.close = Price::from("1.04"),
            "volume" => correction.volume = Quantity::from("18.000"),
            "price_precision" => {
                correction.open = Price::from("1.010");
                correction.high = Price::from("1.050");
                correction.low = Price::from("0.990");
                correction.close = Price::from("1.030");
            }
            "size_precision" => correction.volume = Quantity::from("17.0000"),
            "ts_event" => correction.ts_event = UnixNanos::from(59_000_000_000),
            "ts_init" => correction.ts_init = UnixNanos::from(60_500_000_000),
            _ => unreachable!(),
        }

        let next = Bar {
            ts_event: UnixNanos::from(120_000_000_000),
            ts_init: UnixNanos::from(121_000_000_000),
            ..first
        };

        writer.core.write_data(Data::Bar(correction)).unwrap();
        writer.core.write_data(Data::Bar(next)).unwrap();
        let work = writer.prepare_promotion().unwrap().unwrap();
        let files = work.files().to_vec();
        let error = writer.core.finalize_promotion(work.execute()).unwrap_err();
        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();

        let DataBatch::Bar(rows) = catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::Bar))
            .unwrap()
        else {
            panic!("expected bars")
        };

        let expected = if config.use_ts_event_for_ts_init {
            Bar {
                ts_init: first.ts_event,
                ..first
            }
        } else {
            first
        };

        assert!(error.to_string().contains("non-disjoint intervals"));
        assert_eq!(rows.as_ref(), &[expected]);
        assert_eq!(
            catalog
                .get_file_list_from_data_cls(&NautilusDataType::Bar.into())
                .unwrap()
                .len(),
            1
        );
        assert_eq!(files.len(), 1);
        assert!(!directory.path().join(&files[0]).exists());
        assert!(
            directory
                .path()
                .join(format!("{}.refused", files[0]))
                .exists()
        );
    }

    #[rstest]
    fn promotion_sets_aside_file_overlapping_catalog_and_does_not_retry_it() {
        let directory = TempDir::new().unwrap();
        let config = WriterConnectConfig::new(
            directory.path().join("live/run-overlap").to_string_lossy(),
            Some(local_catalog(&directory)),
        );
        let mut writer =
            ParquetWriter::new(&config, WriterClock::Test(Arc::new(AtomicU64::new(1)))).unwrap();

        let quote_at = |timestamp: u64| QuoteTick {
            ts_event: UnixNanos::from(timestamp),
            ts_init: UnixNanos::from(timestamp),
            ..sample_quote()
        };

        writer.core.write_data(Data::Quote(quote_at(10))).unwrap();
        writer.core.write_data(Data::Quote(quote_at(30))).unwrap();
        writer.promote_now().unwrap();

        writer.core.write_data(Data::Quote(quote_at(20))).unwrap();
        let work = writer.prepare_promotion().unwrap().unwrap();
        let files = work.files().to_vec();
        let error = writer.core.finalize_promotion(work.execute()).unwrap_err();
        let retry = writer.prepare_promotion().unwrap();
        writer.core.write_data(Data::Quote(quote_at(40))).unwrap();
        writer.promote_now().unwrap();
        writer.core.close().unwrap();

        let catalog = ParquetDataCatalog::new(directory.path(), None, None, None, None);
        let run = catalog.read_live_run("run-overlap").unwrap();
        let manifest: serde_json::Value = serde_json::from_slice(
            &fs::read(
                directory
                    .path()
                    .join("live/run-overlap")
                    .join(RUN_MANIFEST_FILENAME),
            )
            .unwrap(),
        )
        .unwrap();

        let refused = "live/run-overlap/quotes/quotes_1-1.feather.refused";
        assert_eq!(files, ["live/run-overlap/quotes/quotes_1-1.feather"]);
        assert_eq!(
            error.to_string(),
            format!(
                "Parquet promotion failed for Feather file '{}', set aside as '{refused}': \
                 Writing promoted groups for data/quotes/AUDUSD.SIM would create non-disjoint \
                 intervals. Existing intervals: [(10, 30)]",
                files[0],
            ),
        );
        assert!(!directory.path().join(&files[0]).exists());
        assert!(directory.path().join(refused).exists());
        assert!(retry.is_none());
        assert_eq!(
            run,
            [10, 20, 30, 40].map(|timestamp| Data::Quote(quote_at(timestamp)))
        );
        assert_eq!(manifest["status"], "failed");
        assert_eq!(writer.run_state.lock().unwrap().status, RunStatus::Failed);
    }

    #[rstest]
    fn reopened_run_with_refused_file_closes_failed(
        #[values(false, true)] promote_on_close: bool,
        #[values(false, true)] write_new_data: bool,
    ) {
        let directory = TempDir::new().unwrap();
        let run = directory.path().join("live/run-reopen");
        fs::create_dir_all(run.join("quotes")).unwrap();
        fs::write(run.join("quotes/quotes_1.feather.refused"), b"refused").unwrap();
        let mut config =
            WriterConnectConfig::new(run.to_string_lossy(), Some(local_catalog(&directory)));
        config.promote_on_close = promote_on_close;

        let manifest_fields = || {
            let manifest: serde_json::Value =
                serde_json::from_slice(&fs::read(run.join(RUN_MANIFEST_FILENAME)).unwrap())
                    .unwrap();
            (manifest["status"].clone(), manifest["empty"].clone())
        };

        let mut writer =
            ParquetWriter::new(&config, WriterClock::Test(Arc::new(AtomicU64::new(1)))).unwrap();
        let opened = manifest_fields();

        if write_new_data {
            StreamingSink::write_data(&mut writer, Data::Quote(sample_quote())).unwrap();
        }

        let before_close = manifest_fields();
        StreamingSink::close(&mut writer).unwrap();
        drop(writer);

        let expected = (serde_json::json!("failed"), serde_json::json!(false));
        assert_eq!(
            [opened, before_close, manifest_fields()],
            [expected.clone(), expected.clone(), expected]
        );
    }

    #[rstest]
    #[case::promoted(&[], "promoted")]
    #[case::refused(&[10, 30], "failed")]
    fn promotion_status_wins_in_either_order_with_first_write(
        #[case] catalog: &[u64],
        #[case] expected: &str,
        #[values(false, true)] first_write_before_promotion: bool,
    ) {
        let directory = TempDir::new().unwrap();
        let run = directory.path().join("live/run-race");
        let mut config =
            WriterConnectConfig::new(run.to_string_lossy(), Some(local_catalog(&directory)));
        config.delete_feather_after_promotion = true;

        let quote_at = |timestamp: u64| QuoteTick {
            ts_event: UnixNanos::from(timestamp),
            ts_init: UnixNanos::from(timestamp),
            ..sample_quote()
        };

        let clock = WriterClock::Test(Arc::new(AtomicU64::new(1)));
        let mut seed = ParquetWriter::new(&config, clock.clone()).unwrap();
        for &timestamp in catalog {
            StreamingSink::write_data(&mut seed, Data::Quote(quote_at(timestamp))).unwrap();
        }
        StreamingSink::close(&mut seed).unwrap();
        drop(seed);

        let mut writer = ParquetWriter::new(&config, clock).unwrap();
        writer.core.write_data(Data::Quote(quote_at(20))).unwrap();
        let work = writer.prepare_promotion().unwrap().unwrap();

        if first_write_before_promotion {
            writer.mark_non_empty().unwrap();
        }

        let result = work.execute();

        if !first_write_before_promotion {
            writer.mark_non_empty().unwrap();
        }

        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(run.join(RUN_MANIFEST_FILENAME)).unwrap()).unwrap();
        let finalized = writer.core.finalize_promotion(result);
        StreamingSink::close(&mut writer).unwrap();

        assert_eq!(finalized.is_err(), expected == "failed");
        assert_eq!(manifest["status"], expected);
        assert_eq!(manifest["empty"], false);
    }

    #[rstest]
    fn finalizing_older_promotion_does_not_republish_manifest() {
        let directory = TempDir::new().unwrap();
        let run = directory.path().join("live/run-overlap");
        let config =
            WriterConnectConfig::new(run.to_string_lossy(), Some(local_catalog(&directory)));
        let mut writer =
            ParquetWriter::new(&config, WriterClock::Test(Arc::new(AtomicU64::new(1)))).unwrap();

        let quote_at = |timestamp: u64| QuoteTick {
            ts_event: UnixNanos::from(timestamp),
            ts_init: UnixNanos::from(timestamp),
            ..sample_quote()
        };

        StreamingSink::write_data(&mut writer, Data::Quote(quote_at(10))).unwrap();
        StreamingSink::write_data(&mut writer, Data::Quote(quote_at(30))).unwrap();
        writer.promote_now().unwrap();
        StreamingSink::write_data(&mut writer, Data::Quote(quote_at(40))).unwrap();
        let promoted = writer.prepare_promotion().unwrap().unwrap().execute();
        StreamingSink::write_data(&mut writer, Data::Quote(quote_at(20))).unwrap();
        let refused = writer.prepare_promotion().unwrap().unwrap().execute();
        let path = run.join(RUN_MANIFEST_FILENAME);
        let failed_manifest = fs::read(&path).unwrap();

        writer.core.finalize_promotion(promoted).unwrap();
        let after = fs::read(&path).unwrap();
        writer.core.finalize_promotion(refused).unwrap_err();
        StreamingSink::close(&mut writer).unwrap();

        assert_eq!(after, failed_manifest);
        let manifest: serde_json::Value = serde_json::from_slice(&after).unwrap();
        assert_eq!(manifest["status"], "failed");
    }

    #[rstest]
    fn refused_manifest_is_republished_after_storage_recovers() {
        let directory = TempDir::new().unwrap();
        let run = directory.path().join("live/run-retry-manifest");
        let config =
            WriterConnectConfig::new(run.to_string_lossy(), Some(local_catalog(&directory)));
        let mut writer =
            ParquetWriter::new(&config, WriterClock::Test(Arc::new(AtomicU64::new(1)))).unwrap();
        let quote = sample_quote();
        StreamingSink::write_data(&mut writer, Data::Quote(quote)).unwrap();
        writer.promote_now().unwrap();
        StreamingSink::write_data(&mut writer, Data::Quote(quote)).unwrap();
        let work = writer.prepare_promotion().unwrap().unwrap();

        let path = run.join(RUN_MANIFEST_FILENAME);
        let promoted_manifest = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let result = work.execute();
        fs::remove_dir(&path).unwrap();
        fs::write(&path, promoted_manifest).unwrap();

        let error = writer.finalize_all(vec![result]).unwrap_err();
        StreamingSink::close(&mut writer).unwrap();
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();

        assert!(
            error
                .to_string()
                .contains("failed to record failed run state")
        );
        assert_eq!(manifest["status"], "failed");
        assert_eq!(manifest["empty"], false);
    }

    #[cfg(unix)]
    #[rstest]
    #[case::symlink(true)]
    #[case::parent_inside_environment(false)]
    fn promotion_and_manifest_use_resolved_run_directory(#[case] symlink: bool) {
        let directory = TempDir::new().unwrap();
        let base = directory.path().join("base");
        let (run, physical_run, unrelated_run) = if symlink {
            let other = directory.path().join("other");
            let target = other.join("subdir");
            fs::create_dir(&base).unwrap();
            fs::create_dir_all(&target).unwrap();
            std::os::unix::fs::symlink(target, base.join("link")).unwrap();
            (
                base.join("link/../live/run-resolved"),
                other.join("live/run-resolved"),
                base.join("live/run-resolved"),
            )
        } else {
            fs::create_dir_all(base.join("live/extra")).unwrap();
            (
                base.join("live/extra/../run-resolved"),
                base.join("live/run-resolved"),
                base.join("live/extra/live/run-resolved"),
            )
        };
        let config =
            WriterConnectConfig::new(run.to_string_lossy(), Some(local_catalog(&directory)));
        let mut writer =
            ParquetWriter::new(&config, WriterClock::Test(Arc::new(AtomicU64::new(1)))).unwrap();
        let quote = sample_quote();
        StreamingSink::write_data(&mut writer, Data::Quote(quote)).unwrap();
        StreamingSink::close(&mut writer).unwrap();
        drop(writer);

        let path = physical_run.join(RUN_MANIFEST_FILENAME);
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();

        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();
        let quotes = catalog.query::<QuoteTick>().execute().unwrap();

        assert_eq!(quotes, vec![quote]);
        assert_eq!(manifest["status"], "promoted");
        assert_eq!(manifest["empty"], false);
        assert!(!unrelated_run.join(RUN_MANIFEST_FILENAME).exists());
    }

    #[rstest]
    fn reopened_run_promotion_records_run_non_empty() {
        let directory = TempDir::new().unwrap();
        let run = directory.path().join("live/run-retained");
        let config =
            WriterConnectConfig::new(run.to_string_lossy(), Some(local_catalog(&directory)));
        let mut retained =
            ParquetWriter::new(&config, WriterClock::Test(Arc::new(AtomicU64::new(1)))).unwrap();
        StreamingSink::write_data(&mut retained, Data::Quote(sample_quote())).unwrap();
        retained.core.close().unwrap();
        drop(retained);

        let mut writer =
            ParquetWriter::new(&config, WriterClock::Test(Arc::new(AtomicU64::new(1)))).unwrap();
        writer.promote_now().unwrap();
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(run.join(RUN_MANIFEST_FILENAME)).unwrap()).unwrap();
        writer.core.close().unwrap();

        assert_eq!(manifest["status"], "promoted");
        assert_eq!(manifest["empty"], false);
    }

    #[rstest]
    fn promotion_keeps_source_queued_when_catalog_overlaps_itself() {
        let directory = TempDir::new().unwrap();
        let config = WriterConnectConfig::new(
            directory.path().join("live/run-repair").to_string_lossy(),
            Some(local_catalog(&directory)),
        );
        let mut writer =
            ParquetWriter::new(&config, WriterClock::Test(Arc::new(AtomicU64::new(1)))).unwrap();

        let quote_at = |timestamp: u64| QuoteTick {
            ts_event: UnixNanos::from(timestamp),
            ts_init: UnixNanos::from(timestamp),
            ..sample_quote()
        };

        writer.core.write_data(Data::Quote(quote_at(10))).unwrap();
        writer.core.write_data(Data::Quote(quote_at(30))).unwrap();
        writer.promote_now().unwrap();

        let quotes = directory.path().join("data/quotes/AUDUSD.SIM");
        let promoted = fs::read_dir(&quotes)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let overlapping = timestamps_to_filename(UnixNanos::from(20), UnixNanos::from(25));
        fs::copy(promoted, quotes.join(overlapping)).unwrap();

        writer.core.write_data(Data::Quote(quote_at(40))).unwrap();
        let work = writer.prepare_promotion().unwrap().unwrap();
        let files = work.files().to_vec();
        let error = writer.core.finalize_promotion(work.execute()).unwrap_err();
        let retry = writer.prepare_promotion().unwrap();
        writer.core.close().unwrap();

        assert_eq!(
            error.to_string(),
            format!(
                "Parquet promotion failed for Feather file '{}': Writing promoted groups for \
                 data/quotes/AUDUSD.SIM would create non-disjoint intervals. Existing \
                 intervals: [(10, 30), (20, 25)]",
                files[0],
            ),
        );
        assert!(directory.path().join(&files[0]).exists());
        assert_eq!(retry.unwrap().files(), files);
    }

    #[rstest]
    fn finalize_all_reports_and_releases_every_failed_promotion() {
        let directory = TempDir::new().unwrap();
        let config = WriterConnectConfig::new(
            directory.path().join("live/run-both").to_string_lossy(),
            Some(local_catalog(&directory)),
        );
        let mut writer =
            ParquetWriter::new(&config, WriterClock::Test(Arc::new(AtomicU64::new(1)))).unwrap();
        let schedule = writer.core.promotion_driver.schedule();
        let failed = |file: &str| PromotionResult {
            files: vec![file.to_string()],
            committed_paths: Vec::new(),
            deleted_paths: Vec::new(),
            refused_paths: Vec::new(),
            partial_converted: Vec::new(),
            run_state_recorded: true,
            converted: Err(anyhow::anyhow!("{file} refused")),
        };
        schedule_new_paths(&schedule, vec!["a.feather".into(), "b.feather".into()]).unwrap();

        let error = writer
            .finalize_all(vec![failed("a.feather"), failed("b.feather")])
            .unwrap_err();

        assert_eq!(error.to_string(), "a.feather refused; b.feather refused");
        assert_scheduled_count(&schedule, 0);
    }

    #[rstest]
    fn set_aside_keeps_earlier_refused_file_with_same_name() {
        let directory = TempDir::new().unwrap();
        let mut backend = ParquetPromotionBackend::new(
            &local_catalog(&directory),
            Arc::default(),
            test_run_state(&directory),
        )
        .unwrap();
        let source = FeatherSessionSource::new(
            create_storage_backend_from_path(directory.path().to_str().unwrap(), None).unwrap(),
            Environment::Live,
            "run-1",
        );
        let quotes = directory.path().join("live/run-1/quotes");
        fs::create_dir_all(&quotes).unwrap();
        fs::write(quotes.join("quotes_1.feather.refused"), b"earlier").unwrap();
        fs::write(quotes.join("quotes_1.feather"), b"revised").unwrap();

        let refused = backend
            .set_aside_file(&source, "live/run-1/quotes/quotes_1.feather")
            .unwrap();

        assert_eq!(refused, "live/run-1/quotes/quotes_1.1.feather.refused");
        assert!(!quotes.join("quotes_1.feather").exists());
        assert_eq!(
            fs::read(quotes.join("quotes_1.feather.refused")).unwrap(),
            b"earlier"
        );
        assert_eq!(
            fs::read(quotes.join("quotes_1.1.feather.refused")).unwrap(),
            b"revised"
        );
    }

    #[cfg(unix)]
    #[rstest]
    fn set_aside_keeps_occupied_name_when_its_target_is_missing() {
        let directory = TempDir::new().unwrap();
        let mut backend = ParquetPromotionBackend::new(
            &local_catalog(&directory),
            Arc::default(),
            test_run_state(&directory),
        )
        .unwrap();
        let source = FeatherSessionSource::new(
            create_storage_backend_from_path(directory.path().to_str().unwrap(), None).unwrap(),
            Environment::Live,
            "run-1",
        );
        let quotes = directory.path().join("live/run-1/quotes");
        fs::create_dir_all(&quotes).unwrap();
        let occupied = quotes.join("quotes_1.feather.refused");
        std::os::unix::fs::symlink("missing.feather", &occupied).unwrap();
        fs::write(quotes.join("quotes_1.feather"), b"revised").unwrap();

        let refused = backend
            .set_aside_file(&source, "live/run-1/quotes/quotes_1.feather")
            .unwrap();

        assert_eq!(refused, "live/run-1/quotes/quotes_1.1.feather.refused");
        assert_eq!(
            fs::read_link(occupied).unwrap(),
            Path::new("missing.feather")
        );
        assert_eq!(
            fs::read(directory.path().join(refused)).unwrap(),
            b"revised"
        );
    }

    #[rstest]
    fn concurrent_writers_keep_refusals_with_colliding_numbered_names() {
        let directory = TempDir::new().unwrap();
        let catalog = local_catalog(&directory);
        let source = FeatherSessionSource::new(
            create_storage_backend_from_path(directory.path().to_str().unwrap(), None).unwrap(),
            Environment::Live,
            "run-1",
        );
        let quotes = directory.path().join("live/run-1/quotes");
        fs::create_dir_all(&quotes).unwrap();
        fs::write(quotes.join("quotes_1.feather.refused"), b"earlier").unwrap();
        fs::write(quotes.join("quotes_1.feather"), b"first").unwrap();
        fs::write(quotes.join("quotes_1.1.feather"), b"second").unwrap();

        let start = std::sync::Barrier::new(2);
        let [first, second] = std::thread::scope(|scope| {
            [
                "live/run-1/quotes/quotes_1.feather",
                "live/run-1/quotes/quotes_1.1.feather",
            ]
            .map(|file| {
                let mut backend = ParquetPromotionBackend::new(
                    &catalog,
                    Arc::default(),
                    test_run_state(&directory),
                )
                .unwrap();
                let source = &source;
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    backend.set_aside_file(source, file).unwrap()
                })
            })
            .map(|thread| thread.join().unwrap())
        });

        assert_ne!(first, second);
        assert_eq!(fs::read(directory.path().join(first)).unwrap(), b"first");
        assert_eq!(fs::read(directory.path().join(second)).unwrap(), b"second");
        assert_eq!(
            fs::read(quotes.join("quotes_1.feather.refused")).unwrap(),
            b"earlier"
        );
    }

    #[rstest]
    fn bar_replay_manual_conversion_is_idempotent() {
        let directory = TempDir::new().unwrap();
        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();
        let first = sample_bar();

        let next = Bar {
            ts_event: UnixNanos::from(120_000_000_000),
            ts_init: UnixNanos::from(121_000_000_000),
            ..first
        };

        for run in ["first", "restart"] {
            let mut writer = FeatherWriter::new(
                directory.path().join("backtest").join(run),
                WriterClock::Test(Arc::new(AtomicU64::new(0))),
                RotationConfig::NoRotation,
                None,
                None,
            );
            writer.write(first).unwrap();
            if run == "restart" {
                writer.write(next).unwrap();
            }

            writer.close().unwrap();
            catalog
                .convert_stream_to_data(
                    run,
                    &NautilusDataType::Bar.into(),
                    Environment::Backtest,
                    None,
                    true,
                )
                .unwrap();
        }

        let DataBatch::Bar(rows) = catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::Bar))
            .unwrap()
        else {
            panic!("expected bars")
        };

        assert_eq!(
            rows.as_ref(),
            &[
                Bar {
                    ts_init: first.ts_event,
                    ..first
                },
                Bar {
                    ts_init: next.ts_event,
                    ..next
                },
            ]
        );
        assert_eq!(
            catalog
                .get_file_list_from_data_cls(&NautilusDataType::Bar.into())
                .unwrap()
                .len(),
            2
        );
    }

    fn sample_bar() -> Bar {
        Bar::new(
            BarType::from("AUD/USD.SIM-1-MINUTE-LAST-EXTERNAL"),
            Price::from("1.01"),
            Price::from("1.05"),
            Price::from("0.99"),
            Price::from("1.03"),
            Quantity::from("17.000"),
            UnixNanos::from(60_000_000_000),
            UnixNanos::from(61_000_000_000),
        )
    }

    #[rstest]
    fn kept_promotions_release_scheduled_paths() {
        let directory = TempDir::new().unwrap();
        let config = WriterConnectConfig::new(
            directory.path().join("live/run-bounded").to_string_lossy(),
            Some(local_catalog(&directory)),
        );
        let mut writer = ParquetWriter::new(&config, WriterClock::Live).unwrap();

        for timestamp in 1..=32 {
            writer
                .core
                .write_data(Data::Quote(QuoteTick {
                    ts_event: UnixNanos::from(timestamp),
                    ts_init: UnixNanos::from(timestamp),
                    ..sample_quote()
                }))
                .unwrap();
            let work = writer.prepare_promotion().unwrap().unwrap();
            assert_eq!(work.files().len(), 1);
            writer.core.finalize_promotion(work.execute()).unwrap();
            assert_scheduled_count(&writer.core.promotion_driver.schedule(), 0);
            assert!(writer.prepare_promotion().unwrap().is_none());
        }

        assert_eq!(
            list_session_feather_files(&writer.source.storage, Environment::Live, "run-bounded")
                .unwrap()
                .len(),
            32
        );
    }

    #[rstest]
    #[case::timer_seal(RotationConfig::NoRotation, false, 1, 2)]
    #[case::close(RotationConfig::NoRotation, true, 1, 3)]
    #[case::rotation(RotationConfig::Size { max_size: 1 }, false, 2, 2)]
    fn sealed_paths_promote_once_and_do_not_resubmit_in_flight(
        #[case] rotation: RotationConfig,
        #[case] close: bool,
        #[case] expected_files: usize,
        #[case] expected_rows: usize,
    ) {
        let directory = TempDir::new().unwrap();
        let mut config = WriterConnectConfig::new(
            directory.path().join("live/run-sealing").to_string_lossy(),
            Some(local_catalog(&directory)),
        );
        config.rotation_config = rotation;
        // Only interval promotion holds the newest rows back, and the hour never elapses here
        config.promotion_interval_ms = Some(3_600_000);
        let mut writer = ParquetWriter::new(&config, WriterClock::Live).unwrap();
        let first = sample_quote();
        let second = QuoteTick {
            ts_event: UnixNanos::from(29),
            ts_init: UnixNanos::from(31),
            ..first
        };
        let newest = QuoteTick {
            ts_event: UnixNanos::from(37),
            ts_init: UnixNanos::from(41),
            ..first
        };
        writer.core.write_data(Data::Quote(first)).unwrap();
        writer.core.write_data(Data::Quote(second)).unwrap();
        writer.core.write_data(Data::Quote(newest)).unwrap();

        if close {
            writer.core.close().unwrap();
        }

        let work = writer.prepare_promotion().unwrap().unwrap();
        let files = work.files().to_vec();
        assert_eq!(files.len(), expected_files);
        assert!(writer.prepare_promotion().unwrap().is_none());
        assert_scheduled_count(&writer.core.promotion_driver.schedule(), expected_files);
        let result = work.execute();
        assert_scheduled_count(&writer.core.promotion_driver.schedule(), 0);
        assert_eq!(result.committed_paths, files);
        assert_eq!(
            writer.core.finalize_promotion(result).unwrap().len(),
            expected_files
        );
        assert!(writer.prepare_promotion().unwrap().is_none());

        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();

        let DataBatch::Quote(rows) = catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::QuoteTick))
            .unwrap()
        else {
            panic!("expected quotes")
        };
        assert_eq!(rows.as_ref(), &[first, second, newest][..expected_rows]);
    }

    #[rstest]
    #[case::space("my data")]
    #[case::non_ascii("Données")]
    #[case::fragment("data#1")]
    #[case::literal_percent("data%20")]
    fn writer_root_path_promotes_and_replays(
        #[case] root_name: &str,
        #[values(false, true)] file_uri: bool,
    ) {
        let directory = TempDir::new().unwrap();
        let root = directory.path().join(root_name);
        let staging = root.join("live/run-root");
        let staging_uri = if file_uri {
            normalize_path_to_uri(&staging.to_string_lossy()).unwrap()
        } else {
            staging.to_string_lossy().into_owned()
        };
        let config = WriterConnectConfig::new(staging_uri, Some(local_catalog(&directory)));
        let clock = WriterClock::Test(Arc::new(AtomicU64::new(0)));
        let quote = sample_quote();
        let mut writer = ParquetWriter::new(&config, clock.clone()).unwrap();
        writer.core.write_data(Data::Quote(quote)).unwrap();
        let work = writer.prepare_promotion().unwrap().unwrap();
        assert_eq!(work.files(), &["live/run-root/quotes/quotes_0.feather"]);
        let promoted = writer.core.finalize_promotion(work.execute()).unwrap();
        assert_eq!(promoted.len(), 1);
        assert!(writer.prepare_promotion().unwrap().is_none());
        drop(writer);

        let mut restarted = ParquetWriter::new(&config, clock).unwrap();
        let work = restarted.prepare_promotion().unwrap().unwrap();
        assert_eq!(work.files(), &["live/run-root/quotes/quotes_0.feather"]);
        assert_eq!(
            restarted.core.finalize_promotion(work.execute()).unwrap(),
            promoted
        );
        assert!(restarted.prepare_promotion().unwrap().is_none());

        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();

        let DataBatch::Quote(rows) = catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::QuoteTick))
            .unwrap()
        else {
            panic!("expected quotes")
        };
        assert_eq!(rows.as_ref(), &[quote]);
    }

    #[rstest]
    fn parent_relative_writer_path_promotes_and_replays() {
        let directory = TempDir::new_in(".").unwrap();
        let current = std::env::current_dir().unwrap();
        let staging = PathBuf::from("..")
            .join(current.file_name().unwrap())
            .join(directory.path().file_name().unwrap())
            .join("live/run-relative");
        let config =
            WriterConnectConfig::new(staging.to_string_lossy(), Some(local_catalog(&directory)));
        let clock = WriterClock::Test(Arc::new(AtomicU64::new(0)));
        let quote = sample_quote();
        let mut writer = ParquetWriter::new(&config, clock.clone()).unwrap();
        writer.core.write_data(Data::Quote(quote)).unwrap();
        let work = writer.prepare_promotion().unwrap().unwrap();
        assert_eq!(work.files(), &["live/run-relative/quotes/quotes_0.feather"]);
        let promoted = writer.core.finalize_promotion(work.execute()).unwrap();
        assert_eq!(promoted.len(), 1);
        assert!(writer.prepare_promotion().unwrap().is_none());
        drop(writer);

        let mut restarted = ParquetWriter::new(&config, clock).unwrap();
        let work = restarted.prepare_promotion().unwrap().unwrap();
        assert_eq!(work.files(), &["live/run-relative/quotes/quotes_0.feather"]);
        assert_eq!(
            restarted.core.finalize_promotion(work.execute()).unwrap(),
            promoted
        );
        assert!(restarted.prepare_promotion().unwrap().is_none());

        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();

        let DataBatch::Quote(rows) = catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::QuoteTick))
            .unwrap()
        else {
            panic!("expected quotes")
        };
        assert_eq!(rows.as_ref(), &[quote]);
    }

    #[rstest]
    #[case::sealed(false)]
    #[case::partial(true)]
    fn restart_discovers_crashed_files_and_deduplicates_promotions(
        #[case] partial: bool,
        #[values(false, true)] delete_source: bool,
        #[values(false, true)] restage: bool,
    ) {
        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("backtest/run-restart");
        let quote = sample_quote();
        let mut crashed = FeatherWriter::new(
            staging.clone(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::NoRotation,
            None,
            None,
        );
        crashed.write(quote).unwrap();
        crashed.close().unwrap();
        let sealed = staging.join("quotes/quotes_0.feather");

        if partial {
            fs::rename(&sealed, sealed.with_extension(FEATHER_PARTIAL_EXTENSION)).unwrap();
        }

        drop(crashed);
        let mut config =
            WriterConnectConfig::new(staging.to_string_lossy(), Some(local_catalog(&directory)));
        config.delete_feather_after_promotion = restage;
        let clock = WriterClock::Test(Arc::new(AtomicU64::new(0)));
        let mut writer = ParquetWriter::new(&config, clock.clone()).unwrap();
        let source_bytes = fs::read(&sealed).unwrap();
        let work = writer.prepare_promotion().unwrap().unwrap();
        assert_eq!(
            work.files(),
            &["backtest/run-restart/quotes/quotes_0.feather".to_string()]
        );
        let promoted = writer.core.finalize_promotion(work.execute()).unwrap();
        assert_eq!(promoted.len(), 1);
        assert!(writer.prepare_promotion().unwrap().is_none());
        drop(writer);

        if restage {
            assert!(!sealed.exists());
            fs::write(&sealed, source_bytes).unwrap();
        }

        config.delete_feather_after_promotion = delete_source;
        let mut restarted = ParquetWriter::new(&config, clock).unwrap();
        let work = restarted.prepare_promotion().unwrap().unwrap();
        assert_eq!(work.files().len(), 1);
        let files = work.files().to_vec();
        let result = work.execute();
        assert_eq!(result.committed_paths, files);
        assert_eq!(
            result.deleted_paths,
            if delete_source { files } else { Vec::new() }
        );
        assert_eq!(restarted.core.finalize_promotion(result).unwrap(), promoted);
        assert!(restarted.prepare_promotion().unwrap().is_none());
        assert_scheduled_count(&restarted.core.promotion_driver.schedule(), 0);
        assert_eq!(sealed.exists(), !delete_source);

        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();

        let DataBatch::Quote(rows) = catalog
            .query_batch(&CatalogQuery::new(NautilusDataType::QuoteTick))
            .unwrap()
        else {
            panic!("expected quotes")
        };
        assert_eq!(rows.as_ref(), &[quote]);
    }

    #[rstest]
    fn restart_recognizes_retained_sources_after_consolidation() {
        let directory = TempDir::new().unwrap();
        let staging = directory.path().join("live/run-consolidated");
        let config =
            WriterConnectConfig::new(staging.to_string_lossy(), Some(local_catalog(&directory)));
        let clock = WriterClock::Test(Arc::new(AtomicU64::new(0)));

        let [first, second] = [10, 11].map(|timestamp| {
            let timestamp = UnixNanos::from(timestamp);

            QuoteTick {
                ts_event: timestamp,
                ts_init: timestamp,
                ..sample_quote()
            }
        });

        let mut staged = FeatherWriter::new(
            staging,
            clock.clone(),
            RotationConfig::NoRotation,
            None,
            None,
        );

        staged.write(first).unwrap();
        staged.seal().unwrap();
        staged.write(second).unwrap();
        staged.close().unwrap();
        drop(staged);

        let mut writer = ParquetWriter::new(&config, clock.clone()).unwrap();
        StreamingSink::close(&mut writer).unwrap();
        drop(writer);

        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();
        let data_type = NautilusDataType::QuoteTick.into();
        let before = catalog.get_file_list_from_data_cls(&data_type).unwrap();
        catalog
            .consolidate_data(&data_type, None, None, None, None, None)
            .unwrap();
        let consolidated = catalog.get_file_list_from_data_cls(&data_type).unwrap();

        let mut restarted = ParquetWriter::new(&config, clock).unwrap();
        StreamingSink::close(&mut restarted).unwrap();
        let after = catalog.get_file_list_from_data_cls(&data_type).unwrap();
        let quotes = catalog.query::<QuoteTick>().execute().unwrap();

        assert_eq!(before.len(), 2);
        assert_eq!(consolidated.len(), 1);
        assert_eq!(after, consolidated);
        assert_eq!(quotes, [first, second]);
    }

    #[rstest]
    #[case::nested_base("/prefix/catalog/", "prefix/catalog/")]
    #[case::root_base("", "")]
    fn promotion_paths_live_under_the_catalog_base_path(
        #[case] base_path: &str,
        #[case] expected_prefix: &str,
    ) {
        let directory = TempDir::new().unwrap();
        let mut catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();
        catalog.base_path = base_path.to_string();

        let backend = ParquetPromotionBackend {
            catalog,
            legacy_manifest_missing: Arc::default(),
            run_state: test_run_state(&directory),
        };

        assert_eq!(
            backend.manifest_path(),
            ObjectPath::from(format!("{expected_prefix}_nautilus_promotions.json")),
        );
        assert_eq!(
            backend.marker_path("replay-id"),
            ObjectPath::from(format!(
                "{expected_prefix}_nautilus_promotions/\
                 cd3112001080bc2d11985ffe2b8b90b324d336d82c17ddb66127d3a05f08c69c.json"
            )),
        );
    }

    #[rstest]
    fn feather_replay_identity_is_stable_and_ignores_identifier_order() {
        let identity = |identifiers: Option<&[String]>| {
            feather_replay_identity(
                "file:///catalog/backtest/run-1",
                "quotes/AUDUSD.SIM/part-0.feather",
                "content-hash",
                identifiers,
            )
        };

        let unordered = ["B".to_string(), "A".to_string(), "A".to_string()];
        let ordered = ["A".to_string(), "B".to_string()];

        let expected =
            "nautilus-feather:10a9435c28f7536f26653c3fc808571be89bfe769e06c7307cb4743e273a23fd";

        assert_eq!(identity(Some(&unordered)), expected);
        assert_eq!(identity(Some(&ordered)), expected);
        assert_ne!(identity(None), expected);
    }
    fn test_run_state(directory: &TempDir) -> Arc<Mutex<ParquetRunState>> {
        let storage =
            create_storage_backend_from_path(directory.path().to_str().unwrap(), None).unwrap();
        Arc::new(Mutex::new(ParquetRunState::new(storage, false)))
    }
}
