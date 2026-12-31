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

//! Shared storage construction for persistence backends.

use std::{
    collections::BTreeSet,
    fmt::Display,
    fs, io,
    ops::Range,
    path::{Component, PathBuf},
    sync::Arc,
};

use ahash::AHashMap;
use anyhow::Context;
use arrow::record_batch::RecordBatch;
use futures::{
    StreamExt, TryStreamExt,
    stream::{self, BoxStream},
};
use nautilus_common::enums::Environment;
use nautilus_core::time::nanos_since_unix_epoch;
use object_store::{
    CopyOptions, Error as ObjectStoreError, GetOptions, GetRange, GetResult, GetResultPayload,
    ListResult, MultipartUpload, ObjectMeta, ObjectStore, ObjectStoreExt, PutMultipartOptions,
    PutOptions, PutPayload, PutResult, RenameOptions, Result as ObjectStoreResult,
    path::Path as ObjectPath,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use url::Url;

pub use crate::common::paths::normalize_path_to_uri;
use crate::{
    backend::parquet::io::{create_object_store_from_path, decode_object_store_segment},
    common::paths::{
        create_local_directory, environment_directory, environment_from_directory,
        file_uri_to_native_path, local_writer_directory, local_writer_uri, make_object_store_path,
        path_to_file_uri, validate_writer_storage_directory,
    },
    writer::run::RunStatus,
};

/// File name used to represent run sessions, including runs that wrote no data files.
pub const RUN_MANIFEST_FILENAME: &str = "_nautilus_run_manifest.json";

/// Maximum size of a serialized run manifest in bytes.
pub const MAX_RUN_MANIFEST_BYTES: u64 = 64 * 1024;

pub(crate) const MAX_CATALOG_DATA_BYTES: u64 = 256 * 1024 * 1024;
pub(crate) const MAX_CATALOG_ARRAY_BYTES: usize = 512 * 1024 * 1024;

/// Storage-native run manifest shared by catalog and stream writer session discovery.
///
/// The environment is stored as its run folder name, so manifests keep the `kind` field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunManifest {
    pub schema_version: u32,
    #[serde(
        rename = "kind",
        serialize_with = "serialize_environment",
        deserialize_with = "deserialize_environment"
    )]
    pub environment: Environment,
    pub instance_id: String,
    #[serde(
        serialize_with = "serialize_run_status",
        deserialize_with = "deserialize_run_status"
    )]
    pub status: RunStatus,
    pub empty: bool,
    pub created_ts: u64,
}

impl RunManifest {
    /// Creates a run manifest for `status`.
    #[must_use]
    pub fn new(
        environment: Environment,
        instance_id: &str,
        status: RunStatus,
        empty: bool,
    ) -> Self {
        Self {
            schema_version: 1,
            environment,
            instance_id: instance_id.to_string(),
            status,
            empty,
            created_ts: nanos_since_unix_epoch(),
        }
    }
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes the field by reference"
)]
fn serialize_environment<S: Serializer>(
    environment: &Environment,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(environment_directory(*environment))
}

fn deserialize_environment<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Environment, D::Error> {
    let directory = String::deserialize(deserializer)?;
    environment_from_directory(&directory)
        .ok_or_else(|| D::Error::custom(format!("unknown run environment '{directory}'")))
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes the field by reference"
)]
fn serialize_run_status<S: Serializer>(
    status: &RunStatus,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(status.as_str())
}

fn deserialize_run_status<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<RunStatus, D::Error> {
    Ok(RunStatus::from_storage_str(&String::deserialize(
        deserializer,
    )?))
}

/// Native object-store storage handles shared by catalog, session, and stream writers.
#[derive(Clone)]
pub struct StorageBackend {
    /// `object_store` adapter used by DataFusion, Parquet, and existing persistence code.
    pub object_store: Arc<dyn ObjectStore>,
    /// Path prefix inside the object store for URI schemes that carry bucket/container roots.
    pub base_path: String,
    /// Normalized URI used to create this backend.
    pub original_uri: String,
}

impl StorageBackend {
    /// Returns the root URL DataFusion should associate with this object store.
    ///
    /// Delta and external catalog integrations use object-store-relative paths after the object store has
    /// already rooted the operator at the catalog path. Registering the object store at the URI
    /// authority root keeps those relative table paths stable across local, memory, and cloud
    /// storage.
    ///
    /// # Errors
    ///
    /// Returns an error if the original URI cannot be converted into a DataFusion object-store URL.
    pub fn datafusion_root_url(&self) -> anyhow::Result<Url> {
        datafusion_root_url(&self.original_uri)
    }

    /// Lists immediate child directory stems below a storage-relative subdirectory, decoded from
    /// their percent-encoded object-store form.
    ///
    /// This is used by catalog data and run-session discovery so local, memory, and cloud
    /// backends share one object-store listing path.
    ///
    /// # Errors
    ///
    /// Returns an error if the object-store listing fails.
    pub async fn list_directory_stems(&self, subdirectory: &str) -> anyhow::Result<Vec<String>> {
        let directory = make_object_store_path(&self.base_path, [subdirectory]);
        let prefix = ObjectPath::from(format!("{}/", directory.trim_end_matches('/')));
        let prefix_str = format!("{}/", directory.trim_matches('/'));
        let mut stream = self.object_store.list(Some(&prefix));
        let mut stems = BTreeSet::new();

        while let Some(object) = stream.next().await {
            let object = object?;
            let path = object.location.to_string();

            if let Some(relative_path) = path.strip_prefix(&prefix_str)
                && let Some(stem) = relative_path.split('/').find(|segment| !segment.is_empty())
            {
                stems.insert(decode_object_store_segment(stem));
            }
        }

        Ok(stems.into_iter().collect())
    }

    /// Lists files below a storage-relative subdirectory.
    ///
    /// # Errors
    ///
    /// Returns an error if the object-store listing fails.
    pub async fn list_files(
        &self,
        subdirectory: &str,
        suffix: Option<&str>,
    ) -> anyhow::Result<Vec<String>> {
        let directory = make_object_store_path(&self.base_path, [subdirectory]);
        let prefix = ObjectPath::from(format!("{}/", directory.trim_end_matches('/')));
        let mut stream = self.object_store.list(Some(&prefix));
        let mut files = Vec::new();

        while let Some(object) = stream.next().await {
            let object = object?;
            let path = object.location.to_string();
            if suffix.is_none_or(|suffix| path.ends_with(suffix)) {
                files.push(path);
            }
        }

        files.sort();
        Ok(files)
    }

    /// Writes a manifest for a run under the catalog session root.
    ///
    /// # Errors
    ///
    /// Returns an error if manifest serialization or storage writing fails.
    pub async fn write_run_manifest(
        &self,
        environment: Environment,
        instance_id: &str,
        status: RunStatus,
        empty: bool,
    ) -> anyhow::Result<()> {
        let manifest = RunManifest::new(environment, instance_id, status, empty);
        let path = self.run_manifest_path(environment, instance_id);
        self.write_run_manifest_at(&path, &manifest).await
    }

    /// Writes a manifest at the backend root, for writers rooted directly at one run directory.
    ///
    /// # Errors
    ///
    /// Returns an error if manifest serialization or storage writing fails.
    pub async fn write_current_run_manifest(
        &self,
        environment: Environment,
        instance_id: &str,
        status: RunStatus,
        empty: bool,
    ) -> anyhow::Result<()> {
        let manifest = RunManifest::new(environment, instance_id, status, empty);
        let path = ObjectPath::from(make_object_store_path(
            &self.base_path,
            [RUN_MANIFEST_FILENAME],
        ));
        self.write_run_manifest_at(&path, &manifest).await
    }

    /// Reads a run manifest from catalog session storage.
    ///
    /// # Errors
    ///
    /// Returns an error if storage reading or manifest deserialization fails.
    pub async fn read_run_manifest(
        &self,
        environment: Environment,
        instance_id: &str,
    ) -> anyhow::Result<Option<RunManifest>> {
        self.read_run_manifest_at(&self.run_manifest_path(environment, instance_id))
            .await
    }

    /// Lists run IDs from directories and manifests for one environment.
    ///
    /// # Errors
    ///
    /// Returns an error if storage listing or manifest reading fails.
    pub async fn list_run_ids(&self, environment: Environment) -> anyhow::Result<Vec<String>> {
        let directory = environment_directory(environment);
        let mut run_ids = self
            .list_directory_stems(directory)
            .await?
            .into_iter()
            .collect::<BTreeSet<_>>();

        for manifest in self.list_run_manifests(directory).await? {
            run_ids.insert(manifest.instance_id);
        }

        Ok(run_ids.into_iter().collect())
    }

    async fn list_run_manifests(&self, directory: &str) -> anyhow::Result<Vec<RunManifest>> {
        let files = self
            .list_files(directory, Some(RUN_MANIFEST_FILENAME))
            .await?;
        let mut manifests = Vec::new();

        for file in files {
            if let Some(manifest) = self.read_run_manifest_at(&ObjectPath::parse(file)?).await? {
                manifests.push(manifest);
            }
        }

        Ok(manifests)
    }

    async fn read_run_manifest_at(&self, path: &ObjectPath) -> anyhow::Result<Option<RunManifest>> {
        match get_bounded_object(
            self.object_store.as_ref(),
            path,
            MAX_RUN_MANIFEST_BYTES,
            "run manifest",
        )
        .await
        {
            Ok(result) => {
                let bytes = result.bytes().await?;
                let manifest =
                    serde_json::from_slice(&bytes).context("failed to parse run manifest")?;
                Ok(Some(manifest))
            }
            Err(e) if matches!(e.downcast_ref(), Some(ObjectStoreError::NotFound { .. })) => {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    async fn write_run_manifest_at(
        &self,
        path: &ObjectPath,
        manifest: &RunManifest,
    ) -> anyhow::Result<()> {
        let bytes = serde_json::to_vec(manifest)?;
        check_object_size(bytes.len() as u64, MAX_RUN_MANIFEST_BYTES, "run manifest")?;
        self.object_store.put(path, bytes.into()).await?;
        Ok(())
    }

    fn run_manifest_path(&self, environment: Environment, instance_id: &str) -> ObjectPath {
        ObjectPath::from(make_object_store_path(
            &self.base_path,
            [
                environment_directory(environment),
                instance_id,
                RUN_MANIFEST_FILENAME,
            ],
        ))
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CatalogReadError {
    #[error("{kind} is {size} bytes, exceeding the {limit}-byte limit")]
    Size {
        kind: &'static str,
        size: u64,
        limit: u64,
    },
    #[error("object store returned an unexpected range or object version")]
    ObjectChanged,
    #[error("object store body length differs from the declared {expected} bytes")]
    BodyLength { expected: u64 },
    #[error("{kind} exceeds its decoded Arrow array budget")]
    DecodedSize { kind: &'static str },
}

pub(crate) async fn get_bounded_object(
    store: &dyn ObjectStore,
    path: &ObjectPath,
    limit: u64,
    kind: &'static str,
) -> anyhow::Result<GetResult> {
    match store.head(path).await {
        Ok(meta) => check_object_size(meta.size, limit, kind)?,
        Err(e) if can_read_without_head(&e) => {}
        Err(e) => return Err(e.into()),
    }

    // The object can change after HEAD, so use the size and identity from GET
    let result = store.get(path).await?;
    check_object_size(result.meta.size, limit, kind)?;
    let range = 0..result.meta.size;
    bound_object_body(result, range)
}

pub(crate) fn can_read_without_head(error: &ObjectStoreError) -> bool {
    // object_store keeps the HTTP header and status error types private
    match error {
        ObjectStoreError::Generic {
            store: "HTTP",
            source,
        } => source.to_string() == "Content-Length Header missing from response",
        ObjectStoreError::NotFound { source, .. } => source.source().is_some_and(|cause| {
            cause
                .to_string()
                .starts_with("Server returned non-2xx status code: 405 Method Not Allowed:")
        }),
        _ => false,
    }
}

pub(crate) async fn get_object_tail(
    store: &dyn ObjectStore,
    path: &ObjectPath,
    object_size: Option<u64>,
    size: u64,
) -> anyhow::Result<GetResult> {
    let range = match object_size {
        Some(end) => GetRange::Bounded(end.saturating_sub(size)..end),
        None => GetRange::Suffix(size),
    };

    let opts = GetOptions::new().with_range(Some(range));
    let result = store.get_opts(path, opts).await?;

    if object_size.is_some_and(|size| size != result.meta.size) {
        anyhow::bail!(CatalogReadError::ObjectChanged);
    }

    let object_size = result.meta.size;
    let range = object_size.saturating_sub(size)..object_size;
    bound_object_body(result, range)
}

pub(crate) async fn get_object_range(
    store: &dyn ObjectStore,
    meta: &ObjectMeta,
    range: Range<u64>,
) -> anyhow::Result<GetResult> {
    let strong_etag = strong_etag(meta.e_tag.as_deref());
    let opts = GetOptions::new()
        .with_range(Some(range.clone()))
        .with_if_match(strong_etag);
    let result = store.get_opts(&meta.location, opts).await?;
    if result.meta.size != meta.size
        || result.meta.e_tag != meta.e_tag
        || result.meta.version != meta.version
        || (strong_etag.is_none() && result.meta.last_modified != meta.last_modified)
    {
        anyhow::bail!(CatalogReadError::ObjectChanged);
    }

    bound_object_body(result, range)
}

pub(crate) fn strong_etag(etag: Option<&str>) -> Option<&str> {
    etag.filter(|tag| !tag.is_empty() && !tag.starts_with("W/"))
}

fn bound_object_body(mut result: GetResult, range: Range<u64>) -> anyhow::Result<GetResult> {
    if result.range != range {
        anyhow::bail!(CatalogReadError::ObjectChanged);
    }

    if let GetResultPayload::Stream(body) = result.payload {
        let expected = range.end - range.start;

        let bounded =
            stream::try_unfold((body, expected), move |(mut body, remaining)| async move {
                match body.try_next().await? {
                    Some(bytes) if bytes.len() as u64 <= remaining => {
                        let remaining = remaining - bytes.len() as u64;
                        Ok(Some((bytes, (body, remaining))))
                    }
                    None if remaining == 0 => Ok(None),
                    _ => Err(ObjectStoreError::Generic {
                        store: "catalog",
                        source: Box::new(CatalogReadError::BodyLength { expected }),
                    }),
                }
            });

        result.payload = GetResultPayload::Stream(bounded.boxed());
    }

    Ok(result)
}

pub(crate) fn check_object_size(size: u64, limit: u64, kind: &'static str) -> anyhow::Result<()> {
    if size > limit {
        anyhow::bail!(CatalogReadError::Size { kind, size, limit });
    }

    Ok(())
}

pub(crate) fn retain_catalog_batch(
    batches: &mut Vec<RecordBatch>,
    batch: RecordBatch,
    remaining_bytes: &mut usize,
    kind: &'static str,
) -> anyhow::Result<()> {
    let size = batch.get_array_memory_size();
    retain_catalog_batch_of_size(batches, batch, size, remaining_bytes, kind)
}

pub(crate) fn retain_catalog_batch_of_size(
    batches: &mut Vec<RecordBatch>,
    batch: RecordBatch,
    size: usize,
    remaining_bytes: &mut usize,
    kind: &'static str,
) -> anyhow::Result<()> {
    *remaining_bytes = remaining_bytes
        .checked_sub(size)
        .ok_or(CatalogReadError::DecodedSize { kind })?;
    batches.push(batch);
    Ok(())
}

/// Returns the root URL DataFusion should use when registering a storage backend's object store.
///
/// # Errors
///
/// Returns an error if `uri` is not a valid storage URI.
pub fn datafusion_root_url(uri: &str) -> anyhow::Result<Url> {
    if uri.starts_with("memory://") {
        return Url::parse("memory:///")
            .map_err(|e| anyhow::anyhow!("Invalid memory object-store root URL: {e}"));
    }

    let mut url = Url::parse(uri)?;
    url.set_path("/");
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

/// Resolves a storage location for overlap checks without creating files.
///
/// Local paths follow existing symlinks and normalize missing suffixes. Remote locations use
/// the same URL parsing as their storage backend.
///
/// # Errors
///
/// Returns an error if the URI is invalid or an existing local prefix cannot be resolved.
pub fn normalize_storage_location(path: &str) -> anyhow::Result<String> {
    let uri = normalize_path_to_uri(path)?;
    if uri.starts_with("file://") {
        let path = std::path::absolute(file_uri_to_native_path(&uri))?;
        let mut resolved = PathBuf::new();

        for component in path.components() {
            match component {
                Component::CurDir => {}
                component @ (Component::Prefix(_) | Component::RootDir) => resolved.push(component),
                Component::ParentDir => {
                    resolved.pop();
                }
                component => {
                    resolved.push(component);
                    match fs::canonicalize(&resolved) {
                        Ok(canonical) => resolved = canonical,
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e.into()),
                    }
                }
            }
        }

        return Ok(path_to_file_uri(&resolved.to_string_lossy())
            .trim_end_matches('/')
            .to_string());
    }

    let mut url = Url::parse(&uri)?;
    if url.scheme() == "gcs" {
        url.set_scheme("gs")
            .map_err(|()| anyhow::anyhow!("invalid storage scheme"))?;
    }

    url.set_fragment(None);
    url.set_query(None);
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// Creates an object-store storage backend from a Nautilus storage URI.
///
/// # Errors
///
/// Returns an error if the URI cannot be parsed or the requested storage service is not enabled.
#[cfg_attr(not(feature = "cloud"), allow(clippy::needless_pass_by_value))]
pub fn create_storage_backend_from_path(
    path: &str,
    storage_options: Option<AHashMap<String, String>>,
) -> anyhow::Result<StorageBackend> {
    let uri = normalize_path_to_uri(path)?;
    if uri.starts_with("memory://") {
        return Ok(storage_backend(
            Arc::new(object_store::memory::InMemory::new()),
            String::new(),
            uri,
        ));
    }

    create_local_directory(&uri)?;

    let (object_store, base_path, original_uri) =
        create_object_store_from_path(&uri, storage_options)?;
    Ok(storage_backend(object_store, base_path, original_uri))
}

pub(crate) fn create_writer_storage(path: &str) -> anyhow::Result<StorageBackend> {
    let uri = local_writer_uri(path)?;
    let directory = local_writer_directory(&uri)?;
    validate_writer_storage_directory(&directory)?;
    let mut storage =
        create_storage_backend_from_path(&format!("file://{}", directory.display()), None)?;

    // Session parsing uses the normalized URI
    storage.original_uri = uri;
    Ok(storage)
}

fn storage_backend(
    inner: Arc<dyn ObjectStore>,
    base_path: String,
    original_uri: String,
) -> StorageBackend {
    StorageBackend {
        object_store: Arc::new(SortedListObjectStore { inner }),
        base_path,
        original_uri,
    }
}

#[derive(Debug)]
struct SortedListObjectStore {
    inner: Arc<dyn ObjectStore>,
}

impl Display for SortedListObjectStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.inner.fmt(f)
    }
}

#[async_trait::async_trait]
impl ObjectStore for SortedListObjectStore {
    async fn put_opts(
        &self,
        location: &ObjectPath,
        payload: PutPayload,
        opts: PutOptions,
    ) -> ObjectStoreResult<PutResult> {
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
        options: GetOptions,
    ) -> ObjectStoreResult<GetResult> {
        self.inner.get_opts(location, options).await
    }

    fn list(
        &self,
        prefix: Option<&ObjectPath>,
    ) -> BoxStream<'static, ObjectStoreResult<ObjectMeta>> {
        let inner = Arc::clone(&self.inner);
        let prefix = prefix.cloned();
        Box::pin(
            futures::stream::once(async move {
                let mut entries = inner.list(prefix.as_ref()).try_collect::<Vec<_>>().await?;
                entries.sort_by(|left, right| left.location.cmp(&right.location));
                Ok::<_, object_store::Error>(futures::stream::iter(entries.into_iter().map(Ok)))
            })
            .try_flatten(),
        )
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&ObjectPath>,
    ) -> ObjectStoreResult<ListResult> {
        let mut result = self.inner.list_with_delimiter(prefix).await?;
        result
            .common_prefixes
            .sort_by(|left, right| left.as_ref().cmp(right.as_ref()));
        result
            .objects
            .sort_by(|left, right| left.location.cmp(&right.location));
        Ok(result)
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

    async fn rename_opts(
        &self,
        from: &ObjectPath,
        to: &ObjectPath,
        opts: RenameOptions,
    ) -> ObjectStoreResult<()> {
        self.inner.rename_opts(from, to, opts).await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use object_store::memory::InMemory;
    use rstest::rstest;
    use tempfile::TempDir;

    use super::*;
    #[cfg(windows)]
    use crate::writer::factory::{WriterConnectConfig, replace_existing_writer_storage_data};

    #[derive(Debug, Default)]
    pub(crate) struct RecordingStore {
        inner: InMemory,
        renames: AtomicUsize,
        reads: Mutex<Vec<(ObjectPath, bool, Option<GetRange>)>>,
        reported_size: Option<(ObjectPath, u64)>,
        reported_etag: Option<String>,
        reported_version: Option<String>,
        head_error: Option<fn(&ObjectPath) -> ObjectStoreError>,
        omit_head_etag: bool,
        omit_etag: bool,
    }

    #[derive(Debug, thiserror::Error)]
    #[error("HEAD request failed")]
    struct HeadRequestError(#[source] io::Error);

    impl RecordingStore {
        pub(crate) fn with_reported_size(path: ObjectPath, size: u64) -> Self {
            Self {
                reported_size: Some((path, size)),
                ..Self::default()
            }
        }

        pub(crate) fn without_head_length() -> Self {
            Self {
                head_error: Some(|_| ObjectStoreError::Generic {
                    store: "HTTP",
                    source: "Content-Length Header missing from response".into(),
                }),
                ..Self::default()
            }
        }

        pub(crate) fn without_head_etag() -> Self {
            Self {
                omit_head_etag: true,
                ..Self::default()
            }
        }

        pub(crate) fn without_etag() -> Self {
            Self {
                omit_etag: true,
                ..Self::default()
            }
        }

        pub(crate) fn reads(&self) -> Vec<(ObjectPath, bool, Option<GetRange>)> {
            self.reads.lock().unwrap().clone()
        }
    }

    impl Display for RecordingStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("recording-store")
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for RecordingStore {
        async fn put_opts(
            &self,
            location: &ObjectPath,
            payload: PutPayload,
            opts: PutOptions,
        ) -> ObjectStoreResult<PutResult> {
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
            options: GetOptions,
        ) -> ObjectStoreResult<GetResult> {
            if self.reported_version.is_some() {
                assert_eq!(options.version, None);
            }

            let head = options.head;
            self.reads
                .lock()
                .unwrap()
                .push((location.clone(), head, options.range.clone()));
            if head && let Some(error) = self.head_error {
                return Err(error(location));
            }

            let mut result = self.inner.get_opts(location, options).await?;
            if head
                && let Some((path, size)) = &self.reported_size
                && path == location
            {
                result.meta.size = *size;
            }

            if let Some(etag) = &self.reported_etag {
                result.meta.e_tag = Some(etag.clone());
            }

            if self.omit_etag || (head && self.omit_head_etag) {
                result.meta.e_tag = None;
            }

            result.meta.version.clone_from(&self.reported_version);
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

        async fn rename_opts(
            &self,
            from: &ObjectPath,
            to: &ObjectPath,
            opts: RenameOptions,
        ) -> ObjectStoreResult<()> {
            self.renames.fetch_add(1, Ordering::Relaxed);
            self.inner.rename_opts(from, to, opts).await
        }
    }

    #[rstest]
    fn storage_backend_forwards_rename_to_inner_store() {
        let inner = Arc::new(RecordingStore::default());

        let storage = storage_backend(inner.clone(), String::new(), "memory://".to_string());
        let from = ObjectPath::from("backtest/run-001/quotes.feather");
        let to = ObjectPath::from("backtest/run-001/quotes-renamed.feather");

        let (moved, source) = futures::executor::block_on(async {
            storage
                .object_store
                .put(&from, b"quotes".to_vec().into())
                .await
                .unwrap();
            storage.object_store.rename(&from, &to).await.unwrap();
            let moved = storage
                .object_store
                .get(&to)
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap();
            (moved, storage.object_store.head(&from).await)
        });

        assert_eq!(inner.renames.load(Ordering::Relaxed), 1);
        assert_eq!(moved.as_ref(), b"quotes");
        assert!(matches!(source, Err(ObjectStoreError::NotFound { .. })));
    }

    #[rstest]
    fn storage_location_resolves_relative_file_uris() {
        assert_eq!(
            normalize_storage_location("file://nautilus-stream-location/new-destination").unwrap(),
            normalize_storage_location("nautilus-stream-location/new-destination").unwrap(),
        );
    }

    #[cfg(windows)]
    #[rstest]
    #[case::native(false)]
    #[case::file_uri(true)]
    fn writer_storage_uses_the_replaced_windows_directory(#[case] file_uri: bool) {
        let directory = TempDir::new().unwrap();

        // Canonicalization supplies a verbatim Windows path without requiring a network share
        let root = directory.path().canonicalize().unwrap();
        let path = root.to_str().unwrap();
        let uri = if file_uri {
            local_writer_uri(path).unwrap()
        } else {
            path.to_string()
        };

        let stale = root.join("existing.feather");
        fs::write(&stale, b"stale").unwrap();
        let config = WriterConnectConfig::new(uri, None);

        replace_existing_writer_storage_data(&config).unwrap();
        let storage = create_writer_storage(&config.uri).unwrap();
        futures::executor::block_on(
            storage
                .object_store
                .put(&ObjectPath::from("new.feather"), b"new".to_vec().into()),
        )
        .unwrap();

        assert!(!stale.exists());
        assert_eq!(fs::read(root.join("new.feather")).unwrap(), b"new");
    }

    #[rstest]
    fn datafusion_root_url_handles_memory_storage() {
        let storage = create_storage_backend_from_path("memory://", None).unwrap();

        assert_eq!(
            storage.datafusion_root_url().unwrap().as_str(),
            "memory:///"
        );
    }

    #[rstest]
    fn datafusion_root_url_handles_local_storage_paths() {
        let temp_dir = TempDir::new().unwrap();
        let storage =
            create_storage_backend_from_path(temp_dir.path().to_str().unwrap(), None).unwrap();

        assert_eq!(storage.datafusion_root_url().unwrap().as_str(), "file:///");
    }

    #[rstest]
    fn datafusion_root_url_handles_file_uri_storage() {
        let storage =
            create_storage_backend_from_path("file:///tmp/nautilus-catalog", None).unwrap();

        assert_eq!(storage.datafusion_root_url().unwrap().as_str(), "file:///");
    }

    #[rstest]
    fn storage_backend_lists_directory_stems() {
        let storage = create_storage_backend_from_path("memory://", None).unwrap();
        futures::executor::block_on(async {
            storage
                .object_store
                .put(
                    &ObjectPath::from("backtest/run-001/quotes.feather"),
                    b"quotes".to_vec().into(),
                )
                .await
                .unwrap();
            storage
                .object_store
                .put(
                    &ObjectPath::from("backtest/run-002/trades.feather"),
                    b"trades".to_vec().into(),
                )
                .await
                .unwrap();
        });

        let runs = futures::executor::block_on(storage.list_directory_stems("backtest")).unwrap();

        assert_eq!(runs, vec!["run-001".to_string(), "run-002".to_string()]);
    }

    #[rstest]
    fn storage_backend_lists_files_with_suffix() {
        let storage = create_storage_backend_from_path("memory://", None).unwrap();
        futures::executor::block_on(async {
            storage
                .object_store
                .put(
                    &ObjectPath::from("live/run-001/quotes.feather"),
                    b"quotes".to_vec().into(),
                )
                .await
                .unwrap();
            storage
                .object_store
                .put(
                    &ObjectPath::from("live/run-001/manifest.json"),
                    b"manifest".to_vec().into(),
                )
                .await
                .unwrap();
        });

        let files =
            futures::executor::block_on(storage.list_files("live/run-001", Some(".feather")))
                .unwrap();

        assert_eq!(files, vec!["live/run-001/quotes.feather".to_string()]);
    }

    #[rstest]
    fn storage_backend_lists_manifest_only_empty_runs() {
        let storage = create_storage_backend_from_path("memory://", None).unwrap();
        futures::executor::block_on(async {
            storage
                .write_run_manifest(
                    Environment::Backtest,
                    "empty-run-001",
                    RunStatus::Completed,
                    true,
                )
                .await
                .unwrap();
        });

        let runs =
            futures::executor::block_on(storage.list_run_ids(Environment::Backtest)).unwrap();
        let manifest = futures::executor::block_on(
            storage.read_run_manifest(Environment::Backtest, "empty-run-001"),
        )
        .unwrap()
        .unwrap();

        assert_eq!(runs, vec!["empty-run-001".to_string()]);
        assert_eq!(manifest.environment, Environment::Backtest);
        assert_eq!(manifest.instance_id, "empty-run-001");
        assert_eq!(manifest.status, RunStatus::Completed);
        assert!(manifest.empty);
        assert_eq!(manifest.schema_version, 1);
    }

    #[rstest]
    fn storage_backend_lists_manifest_of_run_with_encoded_name() {
        let storage = create_storage_backend_from_path("memory://", None).unwrap();
        futures::executor::block_on(storage.write_run_manifest(
            Environment::Backtest,
            "run-é",
            RunStatus::Completed,
            true,
        ))
        .unwrap();

        let manifests = futures::executor::block_on(
            storage.list_run_manifests(environment_directory(Environment::Backtest)),
        )
        .unwrap();
        let manifest =
            futures::executor::block_on(storage.read_run_manifest(Environment::Backtest, "run-é"))
                .unwrap()
                .unwrap();

        assert_eq!(manifests, vec![manifest]);
    }

    #[rstest]
    fn storage_backend_lists_run_ids_with_encoded_name() {
        let storage = create_storage_backend_from_path("memory://", None).unwrap();
        futures::executor::block_on(storage.write_run_manifest(
            Environment::Backtest,
            "run-é",
            RunStatus::Completed,
            true,
        ))
        .unwrap();

        let runs =
            futures::executor::block_on(storage.list_run_ids(Environment::Backtest)).unwrap();

        assert_eq!(runs, vec!["run-é".to_string()]);
    }

    #[rstest]
    fn read_run_manifest_returns_none_for_missing_run() {
        let storage = create_storage_backend_from_path("memory://", None).unwrap();

        let manifest = futures::executor::block_on(
            storage.read_run_manifest(Environment::Backtest, "missing-run"),
        )
        .unwrap();

        assert_eq!(manifest, None);
    }

    #[rstest]
    fn storage_backend_unions_directory_and_manifest_runs() {
        let storage = create_storage_backend_from_path("memory://", None).unwrap();
        futures::executor::block_on(async {
            storage
                .object_store
                .put(
                    &ObjectPath::from("live/run-with-data/quotes.feather"),
                    b"quotes".to_vec().into(),
                )
                .await
                .unwrap();
            storage
                .write_run_manifest(
                    Environment::Live,
                    "empty-run-001",
                    RunStatus::Completed,
                    true,
                )
                .await
                .unwrap();
        });

        let runs = futures::executor::block_on(storage.list_run_ids(Environment::Live)).unwrap();

        assert_eq!(
            runs,
            vec!["empty-run-001".to_string(), "run-with-data".to_string()],
        );
    }

    #[rstest]
    #[case::gcs_alias("gcs://bucket/catalog/", "gs://bucket/catalog")]
    #[case::query_and_fragment("s3://bucket/catalog?versionId=1#part", "s3://bucket/catalog")]
    fn storage_location_normalizes_remote_uris(#[case] path: &str, #[case] expected: &str) {
        assert_eq!(normalize_storage_location(path).unwrap(), expected);
    }

    #[cfg(unix)]
    #[rstest]
    fn storage_location_resolves_symlinks_and_parent_segments() {
        let temp_dir = TempDir::new().unwrap();
        let nested = temp_dir.path().join("source").join("nested");
        fs::create_dir_all(&nested).unwrap();
        let link = temp_dir.path().join("link");
        std::os::unix::fs::symlink(&nested, &link).unwrap();
        let expected = format!(
            "file://{}/new-destination",
            fs::canonicalize(&nested).unwrap().display()
        );

        let through_link =
            normalize_storage_location(link.join("new-destination").to_str().unwrap()).unwrap();
        let through_parent = normalize_storage_location(
            temp_dir
                .path()
                .join("source/missing/../nested/new-destination")
                .to_str()
                .unwrap(),
        )
        .unwrap();

        assert_eq!(through_link, expected);
        assert_eq!(through_parent, expected);
    }

    #[cfg(unix)]
    #[rstest]
    fn storage_location_propagates_errors_other_than_missing_paths() {
        let temp_dir = TempDir::new().unwrap();
        let file = temp_dir.path().join("file");
        fs::write(&file, b"data").unwrap();

        let error = normalize_storage_location(file.join("child").to_str().unwrap()).unwrap_err();

        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::NotADirectory,
        );
    }

    #[rstest]
    fn current_run_manifest_is_readable_from_catalog_root() {
        let inner: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let run = storage_backend(
            inner.clone(),
            "backtest/run-001".to_string(),
            "memory://".to_string(),
        );
        let root = storage_backend(inner, String::new(), "memory://".to_string());

        futures::executor::block_on(run.write_current_run_manifest(
            Environment::Backtest,
            "run-001",
            RunStatus::Completed,
            false,
        ))
        .unwrap();
        let manifest =
            futures::executor::block_on(root.read_run_manifest(Environment::Backtest, "run-001"))
                .unwrap()
                .unwrap();

        assert_eq!(
            manifest,
            RunManifest {
                schema_version: 1,
                environment: Environment::Backtest,
                instance_id: "run-001".to_string(),
                status: RunStatus::Completed,
                empty: false,
                created_ts: manifest.created_ts,
            },
        );
    }

    #[rstest]
    fn run_manifest_stores_environment_folder_and_status_names() {
        let manifest = RunManifest {
            schema_version: 1,
            environment: Environment::Sandbox,
            instance_id: "run-001".to_string(),
            status: RunStatus::InProgress,
            empty: true,
            created_ts: 7,
        };

        let json = serde_json::to_value(&manifest).unwrap();
        let decoded: RunManifest = serde_json::from_value(json.clone()).unwrap();

        assert_eq!(
            json,
            serde_json::json!({
                "schema_version": 1,
                "kind": "sandbox",
                "instance_id": "run-001",
                "status": "in_progress",
                "empty": true,
                "created_ts": 7,
            }),
        );
        assert_eq!(decoded, manifest);
    }

    #[rstest]
    fn run_manifest_rejects_unknown_environment_folder() {
        let error = serde_json::from_value::<RunManifest>(serde_json::json!({
            "schema_version": 1,
            "kind": "paper",
            "instance_id": "run-001",
            "status": "completed",
            "empty": false,
            "created_ts": 7,
        }))
        .unwrap_err();

        assert_eq!(error.to_string(), "unknown run environment 'paper'");
    }

    #[rstest]
    fn run_ids_reject_unreadable_manifest() {
        let storage = create_storage_backend_from_path("memory://", None).unwrap();
        futures::executor::block_on(storage.object_store.put(
            &ObjectPath::from(format!("backtest/run-001/{RUN_MANIFEST_FILENAME}")),
            b"{".to_vec().into(),
        ))
        .unwrap();

        let error =
            futures::executor::block_on(storage.list_run_ids(Environment::Backtest)).unwrap_err();

        assert_eq!(error.to_string(), "failed to parse run manifest");
        assert_eq!(
            error.root_cause().to_string(),
            "EOF while parsing an object at line 1 column 1"
        );
    }

    #[rstest]
    #[case::below(MAX_RUN_MANIFEST_BYTES - 1)]
    #[case::at(MAX_RUN_MANIFEST_BYTES)]
    #[tokio::test]
    async fn catalog_bounds_accept_run_manifest(#[case] size: u64) {
        let path = ObjectPath::from(RUN_MANIFEST_FILENAME);
        let store = Arc::new(RecordingStore::default());
        let storage = storage_backend(store.clone(), String::new(), "memory://".to_string());
        let expected =
            RunManifest::new(Environment::Backtest, "run-001", RunStatus::Completed, true);
        let mut bytes = serde_json::to_vec(&expected).unwrap();
        bytes.resize(usize::try_from(size).unwrap(), b' ');
        store.put(&path, bytes.into()).await.unwrap();

        let manifest = storage.read_run_manifest_at(&path).await.unwrap();

        assert_eq!(manifest, Some(expected));
        assert_eq!(
            store.reads(),
            [(path.clone(), true, None), (path, false, None)]
        );
    }

    #[tokio::test]
    async fn catalog_bounds_reject_run_manifest_before_body_request() {
        let path = ObjectPath::from(RUN_MANIFEST_FILENAME);
        let size = MAX_RUN_MANIFEST_BYTES + 1;
        let store = Arc::new(RecordingStore::with_reported_size(path.clone(), size));
        let storage = storage_backend(store.clone(), String::new(), "memory://".to_string());
        let manifest =
            RunManifest::new(Environment::Backtest, "run-001", RunStatus::Completed, true);
        let bytes = serde_json::to_vec(&manifest).unwrap();
        store.put(&path, bytes.into()).await.unwrap();

        let error = storage.read_run_manifest_at(&path).await.unwrap_err();

        assert!(
            matches!(error.downcast_ref(), Some(CatalogReadError::Size { kind: "run manifest", size: actual, limit: MAX_RUN_MANIFEST_BYTES }) if *actual == size)
        );
        assert_eq!(store.reads(), [(path, true, None)]);
    }

    #[tokio::test]
    async fn catalog_bounds_recheck_size_after_head() {
        let path = ObjectPath::from("data");
        let store = RecordingStore::with_reported_size(path.clone(), 3);
        store.put(&path, b"data".to_vec().into()).await.unwrap();

        let error = get_bounded_object(&store, &path, 3, "test")
            .await
            .unwrap_err();

        assert!(matches!(
            error.downcast_ref(),
            Some(CatalogReadError::Size {
                kind: "test",
                size: 4,
                limit: 3
            })
        ));
        assert_eq!(
            store.reads(),
            [(path.clone(), true, None), (path, false, None)]
        );
    }

    #[rstest]
    #[case::at_limit(4)]
    #[case::over_limit(3)]
    #[tokio::test]
    async fn catalog_bounds_use_get_size_when_http_head_omits_length(#[case] limit: u64) {
        let path = ObjectPath::from("data");

        let store = RecordingStore::without_head_length();

        store.put(&path, b"data".to_vec().into()).await.unwrap();

        let result = get_bounded_object(&store, &path, limit, "test").await;
        if limit == 4 {
            let bytes = result.unwrap().bytes().await.unwrap();
            assert_eq!(bytes.as_ref(), b"data");
        } else {
            let error = result.unwrap_err();
            assert!(matches!(
                error.downcast_ref(),
                Some(CatalogReadError::Size {
                    kind: "test",
                    size: 4,
                    limit: 3
                })
            ));
        }

        assert_eq!(
            store.reads(),
            [(path.clone(), true, None), (path, false, None)]
        );
    }

    #[tokio::test]
    async fn catalog_bounds_propagate_other_http_head_errors() {
        let path = ObjectPath::from("data");

        let store = RecordingStore {
            head_error: Some(|_| ObjectStoreError::Generic {
                store: "HTTP",
                source: "Invalid content length 'bad'".into(),
            }),
            ..RecordingStore::default()
        };

        store.put(&path, b"data".to_vec().into()).await.unwrap();

        let error = get_bounded_object(&store, &path, 4, "test")
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Generic HTTP error: Invalid content length 'bad'"
        );
        assert_eq!(store.reads(), [(path, true, None)]);
    }

    #[tokio::test]
    async fn catalog_bounds_use_get_size_when_http_head_is_not_allowed() {
        let path = ObjectPath::from("data");

        let store = RecordingStore {
            head_error: Some(|path| ObjectStoreError::NotFound {
                path: path.to_string(),
                source: Box::new(HeadRequestError(io::Error::other(
                    "Server returned non-2xx status code: 405 Method Not Allowed: ",
                ))),
            }),
            ..RecordingStore::default()
        };

        store.put(&path, b"data".to_vec().into()).await.unwrap();

        let result = get_bounded_object(&store, &path, 4, "test").await.unwrap();
        let bytes = result.bytes().await.unwrap();

        assert_eq!(bytes.as_ref(), b"data");
        assert_eq!(
            store.reads(),
            [(path.clone(), true, None), (path, false, None)]
        );
    }

    #[tokio::test]
    async fn catalog_bounds_accept_a_matching_strong_etag_without_a_head_timestamp() {
        let path = ObjectPath::from("data");
        let store = InMemory::new();
        store.put(&path, b"data".to_vec().into()).await.unwrap();
        let mut meta = store.head(&path).await.unwrap();
        meta.last_modified = std::time::SystemTime::UNIX_EPOCH.into();

        let result = get_object_range(&store, &meta, 1..3).await.unwrap();
        let bytes = result.bytes().await.unwrap();

        assert_eq!(bytes.as_ref(), b"at");
    }

    #[tokio::test]
    async fn catalog_bounds_ranges_accept_weak_etags() {
        let store = RecordingStore {
            reported_etag: Some("W/\"catalog\"".to_string()),
            ..RecordingStore::default()
        };

        let path = ObjectPath::from("data");
        store.put(&path, b"data".to_vec().into()).await.unwrap();
        let meta = store.head(&path).await.unwrap();

        let result = get_object_range(&store, &meta, 1..3).await.unwrap();
        let bytes = result.bytes().await.unwrap();

        assert_eq!(bytes.as_ref(), b"at");
    }

    #[tokio::test]
    async fn catalog_bounds_range_reads_request_the_current_object() {
        let store = RecordingStore {
            reported_version: Some("current-version".to_string()),
            ..RecordingStore::default()
        };

        let path = ObjectPath::from("data");
        store.put(&path, b"data".to_vec().into()).await.unwrap();
        let meta = store.head(&path).await.unwrap();

        let result = get_object_range(&store, &meta, 1..3).await.unwrap();
        let version = result.meta.version.clone();
        let bytes = result.bytes().await.unwrap();

        assert_eq!(version.as_deref(), Some("current-version"));
        assert_eq!(bytes.as_ref(), b"at");
    }

    #[rstest]
    #[case::short(6)]
    #[case::long(2)]
    #[tokio::test]
    async fn catalog_bounds_verify_declared_body_length(#[case] expected: u64) {
        let store = InMemory::new();
        let path = ObjectPath::from("data");
        store.put(&path, b"data".to_vec().into()).await.unwrap();
        let mut result = store.get(&path).await.unwrap();
        result.range = 0..expected;
        let bounded = bound_object_body(result, 0..expected).unwrap();

        let error = bounded.bytes().await.unwrap_err();

        assert!(matches!(
            error,
            ObjectStoreError::Generic { source, .. }
                if matches!(source.downcast_ref(), Some(CatalogReadError::BodyLength { expected: actual }) if *actual == expected)
        ));
    }

    #[rstest]
    fn catalog_bounds_retain_only_batches_within_aggregate_decoded_budget() {
        use arrow::array::Int64Array;

        let first =
            RecordBatch::try_from_iter([("value", Arc::new(Int64Array::from(vec![11])) as _)])
                .unwrap();
        let second =
            RecordBatch::try_from_iter([("value", Arc::new(Int64Array::from(vec![22])) as _)])
                .unwrap();
        let mut batches = Vec::new();
        let mut remaining = first.get_array_memory_size();
        retain_catalog_batch(&mut batches, first.clone(), &mut remaining, "test").unwrap();
        let error = retain_catalog_batch(&mut batches, second, &mut remaining, "test").unwrap_err();

        assert_eq!(batches, [first]);
        assert_eq!(remaining, 0);
        assert!(matches!(
            error.downcast_ref(),
            Some(CatalogReadError::DecodedSize { kind: "test" })
        ));
    }

    #[cfg(feature = "cloud")]
    #[rstest]
    fn datafusion_root_url_handles_cloud_storage_paths() {
        let storage =
            create_storage_backend_from_path("s3://nautilus-test/catalog/data", None).unwrap();

        assert_eq!(storage.base_path, "catalog/data");
        assert_eq!(
            storage.datafusion_root_url().unwrap().as_str(),
            "s3://nautilus-test/"
        );
    }

    #[cfg(feature = "cloud")]
    #[rstest]
    fn create_storage_backend_rejects_base_path_that_paths_change() {
        let uri = "s3://nautilus-test/préfix";

        let error = create_storage_backend_from_path(uri, None)
            .err()
            .unwrap()
            .to_string();

        assert_eq!(
            error,
            format!(
                "Storage URI '{uri}' has a base path that URL parsing or object-store path \
                 encoding changes; use a base path without spaces, non-ASCII, or reserved \
                 characters"
            )
        );
    }
}
