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

//! Cross-backend path and identifier operations.
//!
//! Holds primitives shared by catalog backends: separator normalization, local
//! path to URI conversion, object-store path constructors, identifier
//! sanitization, and persistence-owned type-to-prefix traits for
//! streaming/session writers. Backend-specific catalog paths are mapped in
//! `crate::catalog::types`.
//!
//! All path splitting in this module normalizes Windows `\` separators first,
//! so parsing behaves identically on every platform. Call sites must use these
//! helpers instead of splitting raw paths on `/`.

use std::{
    fs,
    path::{Component, Path, PathBuf, Prefix},
};

use nautilus_common::enums::Environment;
use nautilus_model::data::NautilusDataType;
use strum::IntoEnumIterator;

use crate::catalog::types::{CatalogDataType, catalog_data_type_from_path};

/// Persistence-owned static path prefix used by streaming/session writers.
pub trait CatalogPathPrefix {
    /// Returns the record family prefix.
    fn path_prefix() -> &'static str;
}

/// Normalizes Windows `\` separators to `/`.
///
/// Object stores and URIs always use forward slashes, while Windows local paths
/// use backslashes. Normalizing before splitting or joining keeps path parsing
/// identical on every platform.
#[must_use]
pub fn normalize_path_separators(path: &str) -> String {
    path.replace('\\', "/")
}

/// Extracts path components using platform-appropriate path parsing.
#[must_use]
pub fn extract_path_components(path_str: &str) -> Vec<String> {
    normalize_path_separators(path_str)
        .split('/')
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

/// Converts a local `PathBuf` to an object store path string.
#[must_use]
pub fn local_to_object_store_path(local_path: &std::path::Path) -> String {
    normalize_path_separators(&local_path.to_string_lossy())
}

/// Joins a base path and components into an object-store path with forward slashes.
///
/// Object stores (S3, GCS, etc.) always expect forward slashes regardless of platform.
#[must_use]
pub fn make_object_store_path<I, S>(base_path: &str, components: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut parts = Vec::new();
    let normalized_base = normalize_path_separators(base_path)
        .trim_end_matches('/')
        .to_string();

    if !normalized_base.is_empty() {
        parts.push(normalized_base);
    }

    for component in components {
        let normalized_component = normalize_path_separators(component.as_ref())
            .trim_start_matches('/')
            .trim_end_matches('/')
            .to_string();

        if !normalized_component.is_empty() {
            parts.push(normalized_component);
        }
    }

    parts.join("/")
}

/// Converts an instrument ID to a URI-safe format by removing forward slashes and replacing
/// carets with underscores. Some instrument IDs contain forward slashes (e.g., "BTC/USD") which
/// are not suitable for use in file paths.
#[must_use]
pub fn urisafe_instrument_id(instrument_id: &str) -> String {
    instrument_id.replace('/', "").replace('^', "_")
}

/// Normalizes a user-supplied identifier for use in directory paths.
///
/// Replaces `//` with `/` and filters out empty segments and `..` to prevent path traversal.
/// Backslashes are normalized first so Windows separators cannot bypass the filter.
#[must_use]
pub fn safe_directory_identifier(identifier: &str) -> String {
    let normalized = normalize_path_separators(identifier).replace("//", "/");
    let segments: Vec<&str> = normalized
        .split('/')
        .filter(|s| !s.is_empty() && *s != "..")
        .collect();
    segments.join("/")
}

/// Extracts the identifier from a file path: typically the second-to-last path component.
///
/// For example, from `data/quotes/EURUSD/file.parquet`, extracts `EURUSD`.
/// Both `/` and `\` separators are recognized so Windows paths resolve identically.
#[must_use]
pub fn extract_identifier_from_path(file_path: &str) -> Option<&str> {
    let parent = file_path.rfind(['/', '\\']).map(|idx| &file_path[..idx])?;
    let identifier = parent
        .rfind(['/', '\\'])
        .map_or(parent, |idx| &parent[idx + 1..]);
    (!identifier.is_empty()).then_some(identifier)
}

/// Makes an identifier safe for use in SQL table names.
///
/// Keeps ASCII alphanumerics and underscores; replaces everything else with `_`, then lowercases.
#[must_use]
pub fn make_sql_safe_identifier(identifier: &str) -> String {
    urisafe_instrument_id(identifier)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// Normalizes a path to URI format for consistent object store usage.
///
/// If the path is already a URI (contains "://"), returns it as-is.
/// Otherwise, converts local paths to file:// URIs with proper cross-platform handling.
///
/// Supported URI schemes:
/// - `s3://` for AWS S3
/// - `gs://` or `gcs://` for Google Cloud Storage
/// - `az://` or `abfs://` for Azure Blob Storage
/// - `http://` or `https://` for HTTP/WebDAV
/// - `file://` for local files
///
/// # Cross-platform Path Handling
///
/// - Unix absolute paths: `/path/to/file` → `file:///path/to/file`
/// - Windows drive paths: `C:\path\to\file` → `file:///C:/path/to/file`
/// - Windows UNC paths: `\\server\share\file` → `file://server/share/file`
/// - Relative paths: converted to absolute using current directory
///
/// # Errors
///
/// Returns an error if the path is relative and the current working directory cannot be
/// resolved.
pub fn normalize_path_to_uri(path: &str) -> anyhow::Result<String> {
    normalize_path_to_uri_with(path, path_to_file_uri)
}

fn normalize_path_to_uri_with(
    path: &str,
    absolute_path_to_uri: fn(&str) -> String,
) -> anyhow::Result<String> {
    if path.contains("://") {
        // Already a URI - return as-is
        Ok(path.to_string())
    } else if is_absolute_path(path) {
        Ok(absolute_path_to_uri(path))
    } else {
        // Relative path - make it absolute first
        let current_dir = std::env::current_dir().map_err(|e| {
            anyhow::anyhow!("Failed to resolve current directory for relative path '{path}': {e}")
        })?;

        let absolute_path = current_dir.join(path);
        Ok(absolute_path_to_uri(&absolute_path.to_string_lossy()))
    }
}

/// Returns the local directory a streaming writer appends its Feather files to.
///
/// Streaming writers append to open local files, so remote storage URIs are rejected.
///
/// # Errors
///
/// Returns an error if `path` is not a local path or `file://` URI, or if a relative path cannot
/// be resolved against the current directory.
pub(crate) fn local_writer_directory(path: &str) -> anyhow::Result<PathBuf> {
    let uri = local_writer_uri(path)?;

    let native = if cfg!(windows)
        && let Some(unc) = uri.strip_prefix("file:////")
        && !is_windows_drive_path(unc.trim_start_matches('/'))
    {
        format!(r"\\{}", unc.replace('/', "\\"))
    } else {
        file_uri_to_native_path(&uri)
    };

    let directory = PathBuf::from(&native);
    if cfg!(windows) && strip_unc_prefix(&native).is_some() {
        let valid_prefix = match directory.components().next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::UNC(host, share) | Prefix::VerbatimUNC(host, share) => {
                    !host.is_empty() && !share.is_empty()
                }
                Prefix::Verbatim(name) => !name.is_empty() && !name.eq_ignore_ascii_case("UNC"),
                _ => true,
            },
            _ => false,
        };

        anyhow::ensure!(
            valid_prefix,
            "Windows UNC writer paths require a server and share"
        );
    }

    Ok(directory)
}

pub(crate) fn local_writer_uri(path: &str) -> anyhow::Result<String> {
    let uri = normalize_path_to_uri_with(path, |path| {
        if cfg!(windows)
            && let Some(unc) = strip_unc_prefix(path)
        {
            // Keep the network prefix in the URI path so legacy file://host/path stays relative
            return format!("file:////{}", normalize_path_separators(unc));
        }

        path_to_file_uri(path)
    })?;

    anyhow::ensure!(
        uri.starts_with("file://"),
        "Streaming writers append to local files, writer path must be local, was {path}"
    );

    Ok(uri)
}

fn strip_unc_prefix(path: &str) -> Option<&str> {
    path.strip_prefix(['/', '\\'])?.strip_prefix(['/', '\\'])
}

pub(crate) fn validate_writer_storage_directory(directory: &Path) -> anyhow::Result<()> {
    // The object store's file URL decoder drops the localhost authority and expects a drive
    if let Some(Component::Prefix(prefix)) = directory.components().next()
        && matches!(
            prefix.kind(),
            Prefix::UNC(host, _) | Prefix::VerbatimUNC(host, _)
                if host.eq_ignore_ascii_case("localhost")
        )
    {
        anyhow::bail!(
            "Windows localhost UNC paths are unsupported for writer storage; use the local disk path"
        );
    }

    Ok(())
}

/// Creates the directory a local path or `file://` URI names, including missing parents.
///
/// Does nothing for a remote URI.
///
/// # Errors
///
/// Returns an error if a relative path cannot be resolved against the current directory, or if
/// the directory cannot be created.
pub fn create_local_directory(path: &str) -> anyhow::Result<()> {
    let uri = normalize_path_to_uri(path)?;

    if uri.starts_with("file://") {
        fs::create_dir_all(file_uri_to_native_path(&uri))?;
    }

    Ok(())
}

/// Returns the folder a streaming writer groups `environment` runs under, below its writer path.
#[must_use]
pub const fn environment_directory(environment: Environment) -> &'static str {
    match environment {
        Environment::Backtest => "backtest",
        Environment::Sandbox => "sandbox",
        Environment::Live => "live",
    }
}

/// Returns the environment whose runs a streaming writer groups under `directory`.
#[must_use]
pub fn environment_from_directory(directory: &str) -> Option<Environment> {
    Environment::iter().find(|environment| environment_directory(*environment) == directory)
}

/// Checks if a path is absolute on any supported platform.
#[must_use]
fn is_absolute_path(path: &str) -> bool {
    path.starts_with('/') || path.starts_with("\\\\") || is_windows_drive_path(path)
}

/// Returns whether `path` is a Windows drive path such as `C:\data` or `C:/data`.
#[must_use]
fn is_windows_drive_path(path: &str) -> bool {
    path.len() >= 3
        && path.chars().nth(1) == Some(':')
        && matches!(path.chars().nth(2), Some('\\' | '/'))
}

/// Returns a `file://` URI for an absolute local catalog path.
///
/// A Windows drive path becomes `file:///C:/...`. UNC paths keep a direct
/// `file://` join because [`file_uri_to_native_path`] does not restore the
/// `\\server\share` prefix from `file://server/share`. A relative path has no
/// `file://` form, so it stays as it is for [`normalize_path_to_uri`] to resolve.
/// An empty path keeps the join, so opening it fails rather than resolving to the
/// current directory.
#[must_use]
pub(crate) fn file_protocol_uri(path: &str) -> String {
    if is_windows_drive_path(path) {
        path_to_file_uri(path)
    } else if path.is_empty() || is_absolute_path(path) {
        format!("file://{path}")
    } else {
        path.to_string()
    }
}

/// Converts an absolute path to a file:// URI with proper platform handling.
#[must_use]
pub(crate) fn path_to_file_uri(path: &str) -> String {
    if path.starts_with('/') {
        // Unix absolute path
        format!("file://{path}")
    } else if path.len() >= 3 && path.chars().nth(1) == Some(':') {
        // Windows drive path - normalize separators and add proper prefix
        let normalized = normalize_path_separators(path);
        format!("file:///{normalized}")
    } else if let Some(without_prefix) = path.strip_prefix("\\\\") {
        // Windows UNC path \\server\share -> file://server/share
        let normalized = normalize_path_separators(without_prefix);
        format!("file://{normalized}")
    } else {
        // Fallback - treat as relative to root
        format!("file://{path}")
    }
}

/// Converts a file:// URI to a native path for the current platform.
/// On Windows, `file:///C:/x/y` becomes `C:\x\y` so `LocalFileSystem` and `std::fs` work correctly.
#[cfg(windows)]
pub(crate) fn file_uri_to_native_path(uri: &str) -> String {
    let without_scheme = uri
        .strip_prefix("file://")
        .or_else(|| uri.strip_prefix("file:"))
        .unwrap_or(uri);
    // Strip leading slash so "/C:/x/y" -> "C:/x/y", then use native separators
    let without_leading = without_scheme.trim_start_matches('/');
    without_leading.replace('/', "\\")
}

/// Converts a file:// URI to a path string for Unix (no-op; `object_store` accepts slash paths).
#[cfg(not(windows))]
pub(crate) fn file_uri_to_native_path(uri: &str) -> String {
    uri.strip_prefix("file://").unwrap_or(uri).to_string()
}

/// Escapes literal `%`, `#`, and `?` characters before parsing a local catalog URI as a URL.
///
/// Local catalog URIs retain filesystem names as written, including percent sequences.
#[must_use]
pub(crate) fn escape_local_file_uri(uri: &str) -> String {
    uri.replace('%', "%25")
        .replace('#', "%23")
        .replace('?', "%3F")
}

/// Returns the catalog type staged by a Feather session path like
/// `backtest/{run_id}/{type}/{...}/file.feather`.
///
/// Custom data is staged under `data/custom/{type_name}/...`. Instrument files return the
/// aggregate instrument family, because their class folder names no staged type.
///
/// # Errors
///
/// Returns an error if the path does not contain the `{environment}/{instance_id}/...`
/// prefix or does not have a recognizable type segment.
pub(crate) fn catalog_data_type_from_session_feather_path(
    path: &str,
    environment: Environment,
    instance_id: &str,
) -> anyhow::Result<CatalogDataType> {
    let components = extract_path_components(path);
    let type_index = session_type_index(&components, environment, instance_id, path)?;
    if has_custom_data_prefix(&components, type_index) {
        let type_name = components.get(type_index + 2).ok_or_else(|| {
            anyhow::anyhow!(
                "Cannot infer custom data type from Feather session path '{path}' for {}/{instance_id}",
                environment_directory(environment)
            )
        })?;

        return Ok(CatalogDataType::from(NautilusDataType::Custom {
            type_name: type_name.clone(),
        }));
    }

    let type_segment = components[type_index].as_str();

    // A flat file's name starts with its type, and a refused one keeps that name
    let type_name = type_segment
        .strip_suffix(".feather")
        .or_else(|| type_segment.strip_suffix(".feather.refused"))
        .and_then(|stem| stem.rsplit_once('_').map(|(type_name, _)| type_name))
        .unwrap_or(type_segment);

    catalog_data_type_from_path(type_name)
}

/// Returns the optional identifier (instrument id, bar type, ...) segment of a
/// Feather session path, or `None` if the path encodes only a type with no
/// identifier (e.g. catalog-level files).
pub(crate) fn identifier_from_session_feather_path(
    path: &str,
    environment: Environment,
    instance_id: &str,
) -> Option<String> {
    let components = extract_path_components(path);
    let type_index = session_type_index(&components, environment, instance_id, path).ok()?;
    if has_custom_data_prefix(&components, type_index) {
        let identifier_start = type_index + 3;
        let file_index = components.len().checked_sub(1)?;
        if identifier_start >= file_index {
            return None;
        }

        return Some(components[identifier_start].clone());
    }

    // Instrument files sit in a class folder, which names no identifier
    if components[type_index] == "instruments" {
        return None;
    }

    let identifier = components.get(type_index + 1)?;
    let file_name = components.last()?;

    if identifier.ends_with(".feather") {
        return None;
    }

    (identifier != file_name).then(|| identifier.clone())
}

fn session_type_index(
    components: &[String],
    environment: Environment,
    instance_id: &str,
    path: &str,
) -> anyhow::Result<usize> {
    let directory = environment_directory(environment);
    components
        .windows(2)
        .position(|window| window[0] == directory && window[1] == instance_id)
        .and_then(|environment_index| environment_index.checked_add(2))
        .filter(|type_index| *type_index < components.len())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Cannot infer data type from Feather session path '{path}' for {directory}/{instance_id}"
            )
        })
}

fn has_custom_data_prefix(components: &[String], type_index: usize) -> bool {
    components.get(type_index).is_some_and(|c| c == "data")
        && components
            .get(type_index + 1)
            .is_some_and(|c| c == "custom")
}

#[cfg(test)]
mod tests {
    use nautilus_core::UUID4;
    use rstest::rstest;
    use tempfile::TempDir;

    use super::*;

    #[rstest]
    fn create_local_directory_creates_local_path_and_skips_remote_uri() {
        let directory = TempDir::new().unwrap();
        let local = directory.path().join("catalog").join("nested");
        let bucket = format!("nautilus-{}", UUID4::new());

        create_local_directory(&local.to_string_lossy()).unwrap();
        create_local_directory(&format!("s3://{bucket}/catalog")).unwrap();

        assert!(local.is_dir());
        // Treating the remote URI as a local path would create it below the working directory
        assert!(!PathBuf::from("s3:").join(&bucket).exists());
    }

    #[rstest]
    fn normalize_path_separators_converts_backslashes() {
        assert_eq!(
            normalize_path_separators(r"C:\catalog\backtest\run-1"),
            "C:/catalog/backtest/run-1",
        );
        assert_eq!(
            normalize_path_separators("C:/catalog/backtest/run-1"),
            "C:/catalog/backtest/run-1",
        );
        assert_eq!(
            normalize_path_separators(r"\\server\share\live\run-2"),
            "//server/share/live/run-2",
        );
    }

    #[rstest]
    fn extract_path_components_handles_platform_separators() {
        assert_eq!(
            extract_path_components(r"C:\catalog\backtest\run-1"),
            vec!["C:", "catalog", "backtest", "run-1"],
        );
        assert_eq!(
            extract_path_components("/catalog/backtest/run-1/"),
            vec!["catalog", "backtest", "run-1"],
        );
        assert!(extract_path_components("").is_empty());
    }

    #[rstest]
    fn extract_identifier_from_path_handles_platform_separators() {
        assert_eq!(
            extract_identifier_from_path("data/quotes/EURUSD/file.parquet"),
            Some("EURUSD"),
        );
        assert_eq!(
            extract_identifier_from_path(r"data\quotes\EURUSD\file.parquet"),
            Some("EURUSD"),
        );
        assert_eq!(
            extract_identifier_from_path(r"C:\data\quotes\EURUSD\file.parquet"),
            Some("EURUSD"),
        );
        assert_eq!(extract_identifier_from_path("file.parquet"), None);
        assert_eq!(extract_identifier_from_path(""), None);
    }

    #[rstest]
    fn safe_directory_identifier_blocks_windows_traversal() {
        assert_eq!(safe_directory_identifier(r"..\\..\\etc"), "etc");
        assert_eq!(safe_directory_identifier("../../etc"), "etc");
        assert_eq!(safe_directory_identifier("run-1"), "run-1");
    }

    #[rstest]
    fn test_normalize_path_to_uri() {
        // Unix absolute paths
        assert_eq!(
            normalize_path_to_uri("/tmp/test").unwrap(),
            "file:///tmp/test"
        );

        // Windows drive paths
        assert_eq!(
            normalize_path_to_uri("C:\\tmp\\test").unwrap(),
            "file:///C:/tmp/test"
        );
        assert_eq!(
            normalize_path_to_uri("C:/tmp/test").unwrap(),
            "file:///C:/tmp/test"
        );
        assert_eq!(
            normalize_path_to_uri("D:\\data\\file.txt").unwrap(),
            "file:///D:/data/file.txt"
        );

        // Windows UNC paths
        assert_eq!(
            normalize_path_to_uri("\\\\server\\share\\file").unwrap(),
            "file://server/share/file"
        );

        // Already URIs - should remain unchanged
        assert_eq!(
            normalize_path_to_uri("s3://bucket/path").unwrap(),
            "s3://bucket/path"
        );
        assert_eq!(
            normalize_path_to_uri("file:///tmp/test").unwrap(),
            "file:///tmp/test"
        );
        assert_eq!(
            normalize_path_to_uri("https://example.com/path").unwrap(),
            "https://example.com/path"
        );
    }

    #[cfg(windows)]
    #[rstest]
    #[case::unc_path(r"\\server\share\live\run-1", r"\\server\share\live\run-1")]
    #[case::unc_uri("file:////server/share/live/run-1", r"\\server\share\live\run-1")]
    #[case::unc_slashes("//server/share/live/run-1", r"\\server\share\live\run-1")]
    #[case::unc_mixed_prefix(r"/\server\share\live\run-1", r"\\server\share\live\run-1")]
    #[case::unc_mixed_prefix_reversed(r"\/server\share\live\run-1", r"\\server\share\live\run-1")]
    #[case::drive_path(r"C:\data\live\run-1", r"C:\data\live\run-1")]
    #[case::drive_uri("file:///C:/data/live/run-1", r"C:\data\live\run-1")]
    #[case::drive_uri_extra_slash("file:////C:/data/live/run-1", r"C:\data\live\run-1")]
    #[case::relative_uri("file://./live/run-1", r".\live\run-1")]
    #[case::parent_uri("file://../live/run-1", r"..\live\run-1")]
    #[case::relative_run("file://stream/./live/run-1", r"stream\.\live\run-1")]
    #[case::relative_root("file://stream/", r"stream\")]
    #[case::legacy_uri("file://reports/stream/live/run-1", r"reports\stream\live\run-1")]
    #[case::legacy_drive_root_uri(
        r"file:///\reports\stream\live\run-1",
        r"\reports\stream\live\run-1"
    )]
    #[case::legacy_localhost_uri(
        "file://localhost/share/live/run-1",
        r"localhost\share\live\run-1"
    )]
    fn local_writer_directory_preserves_windows_roots(#[case] path: &str, #[case] expected: &str) {
        let directory = local_writer_directory(path).unwrap();

        assert_eq!(directory.to_str(), Some(expected));
    }

    #[cfg(windows)]
    #[rstest]
    #[case::native(r"\\server\share\live\run-1", "file:////server/share/live/run-1")]
    #[case::explicit_uri("file:////server/share/live/run-1", "file:////server/share/live/run-1")]
    #[case::legacy_uri("file://reports/stream/live/run-1", "file://reports/stream/live/run-1")]
    fn local_writer_uri_preserves_windows_path_meaning(#[case] path: &str, #[case] expected: &str) {
        assert_eq!(local_writer_uri(path).unwrap(), expected);
    }

    #[cfg(windows)]
    #[rstest]
    #[case::native(r"\\localhost")]
    #[case::explicit_uri("file:////localhost")]
    #[case::explicit_uri_trailing_separator("file:////localhost/")]
    #[case::native_uri(r"file://\\localhost")]
    #[case::verbatim(r"\\?\UNC\localhost")]
    #[case::bare_native(r"\\")]
    #[case::bare_forward_slashes("//")]
    #[case::bare_uri("file:////")]
    #[case::bare_verbatim(r"\\?\")]
    #[case::bare_verbatim_unc(r"\\?\UNC")]
    #[case::bare_verbatim_uri("file:////?/UNC")]
    #[case::over_slashed_native(r"\\\server\share")]
    #[case::over_slashed_uri("file://///server/share")]
    fn local_writer_directory_rejects_incomplete_unc(#[case] path: &str) {
        let error = local_writer_directory(path).unwrap_err();

        assert_eq!(
            error.to_string(),
            "Windows UNC writer paths require a server and share",
        );
    }

    #[rstest]
    fn test_is_absolute_path() {
        // Unix absolute paths
        assert!(is_absolute_path("/tmp/test"));
        assert!(is_absolute_path("/"));

        // Windows drive paths
        assert!(is_absolute_path("C:\\tmp\\test"));
        assert!(is_absolute_path("C:/tmp/test"));
        assert!(is_absolute_path("D:\\"));
        assert!(is_absolute_path("Z:/"));

        // Windows UNC paths
        assert!(is_absolute_path("\\\\server\\share"));
        assert!(is_absolute_path("\\\\localhost\\c$"));

        // Relative paths
        assert!(!is_absolute_path("tmp/test"));
        assert!(!is_absolute_path("./test"));
        assert!(!is_absolute_path("../test"));
        assert!(!is_absolute_path("test.txt"));

        // Edge cases
        assert!(!is_absolute_path(""));
        assert!(!is_absolute_path("C"));
        assert!(!is_absolute_path("C:"));
        assert!(!is_absolute_path("\\"));
    }

    #[rstest]
    fn file_protocol_uri_normalizes_windows_drive_path() {
        assert_eq!(
            file_protocol_uri(r"C:\data\catalog"),
            "file:///C:/data/catalog",
        );
        assert_eq!(
            file_protocol_uri("C:/data/catalog"),
            "file:///C:/data/catalog"
        );
        assert_eq!(file_protocol_uri("/tmp/cat"), "file:///tmp/cat");
        assert_eq!(
            file_protocol_uri(r"\\server\share\catalog"),
            r"file://\\server\share\catalog",
        );
    }

    #[rstest]
    fn test_path_to_file_uri() {
        // Unix absolute paths
        assert_eq!(path_to_file_uri("/tmp/test"), "file:///tmp/test");
        assert_eq!(path_to_file_uri("/"), "file:///");

        // Windows drive paths
        assert_eq!(path_to_file_uri("C:\\tmp\\test"), "file:///C:/tmp/test");
        assert_eq!(path_to_file_uri("C:/tmp/test"), "file:///C:/tmp/test");
        assert_eq!(path_to_file_uri("D:\\"), "file:///D:/");

        // Windows UNC paths
        assert_eq!(
            path_to_file_uri("\\\\server\\share\\file"),
            "file://server/share/file"
        );
        assert_eq!(
            path_to_file_uri("\\\\localhost\\c$\\test"),
            "file://localhost/c$/test"
        );
    }

    #[rstest]
    #[case(Environment::Backtest, "backtest")]
    #[case(Environment::Sandbox, "sandbox")]
    #[case(Environment::Live, "live")]
    fn environment_directory_round_trips(
        #[case] environment: Environment,
        #[case] directory: &str,
    ) {
        assert_eq!(environment_directory(environment), directory);
        assert_eq!(environment_from_directory(directory), Some(environment));
    }

    #[rstest]
    #[case("BACKTEST")]
    #[case("data")]
    #[case("")]
    fn environment_from_directory_rejects_other_folders(#[case] directory: &str) {
        assert_eq!(environment_from_directory(directory), None);
    }

    #[rstest]
    fn session_feather_paths_recover_type_and_identifier() {
        // Feather sessions are written under {environment}/{run_id}/{type}/{identifier?}/file.feather
        // (no `data/` segment: that prefix only appears under the Delta catalog target
        // layout, not under writer staging paths).
        let path = "backtest/run-1/quotes/EURUSD.SIM/0001.feather";
        assert_eq!(
            catalog_data_type_from_session_feather_path(path, Environment::Backtest, "run-1")
                .unwrap(),
            CatalogDataType::from(NautilusDataType::QuoteTick),
        );
        assert_eq!(
            identifier_from_session_feather_path(path, Environment::Backtest, "run-1").as_deref(),
            Some("EURUSD.SIM"),
        );
        assert_eq!(
            catalog_data_type_from_session_feather_path(
                "backtest/run-1/quotes_1000-1.feather",
                Environment::Backtest,
                "run-1",
            )
            .unwrap(),
            CatalogDataType::from(NautilusDataType::QuoteTick),
        );

        let custom = "backtest/run-1/data/custom/MyType/inst/0001.feather";
        assert_eq!(
            catalog_data_type_from_session_feather_path(custom, Environment::Backtest, "run-1")
                .unwrap(),
            CatalogDataType::from(NautilusDataType::Custom {
                type_name: "MyType".to_string(),
            }),
        );
        assert_eq!(
            identifier_from_session_feather_path(custom, Environment::Backtest, "run-1").as_deref(),
            Some("inst"),
        );
    }

    #[rstest]
    #[case::prefixed_custom(
        "catalog/backtest/run-1/data/custom/MyType/inst/0001.feather",
        "custom/MyType",
        Some("inst")
    )]
    #[case::custom_without_identifier(
        "backtest/run-1/data/custom/MyType/0001.feather",
        "custom/MyType",
        None
    )]
    #[case::identifier_named_custom(
        "backtest/run-1/bars/custom/0001.feather",
        "bars",
        Some("custom")
    )]
    #[case::type_without_identifier("backtest/run-1/quotes/0001.feather", "quotes", None)]
    #[case::refused(
        "backtest/run-1/quotes/EURUSD.SIM/0001.feather.refused",
        "quotes",
        Some("EURUSD.SIM")
    )]
    #[case::flat_refused("backtest/run-1/quotes_1000-1.1.feather.refused", "quotes", None)]
    #[case::instrument_class_folder(
        "backtest/run-1/instruments/currency_pair/instruments_1.feather",
        "instruments",
        None
    )]
    fn session_feather_paths_recover_type_and_identifier_from_layouts(
        #[case] path: &str,
        #[case] expected_type: &str,
        #[case] expected_identifier: Option<&str>,
    ) {
        assert_eq!(
            catalog_data_type_from_session_feather_path(path, Environment::Backtest, "run-1")
                .unwrap(),
            catalog_data_type_from_path(expected_type).unwrap(),
        );
        assert_eq!(
            identifier_from_session_feather_path(path, Environment::Backtest, "run-1").as_deref(),
            expected_identifier,
        );
    }

    #[rstest]
    #[case::missing_type_segment(
        "backtest/run-1",
        "Cannot infer data type from Feather session path 'backtest/run-1' for backtest/run-1"
    )]
    #[case::other_instance(
        "backtest/run-2/quotes/0001.feather",
        "Cannot infer data type from Feather session path 'backtest/run-2/quotes/0001.feather' for backtest/run-1"
    )]
    #[case::missing_custom_type(
        "backtest/run-1/data/custom",
        "Cannot infer custom data type from Feather session path 'backtest/run-1/data/custom' for backtest/run-1"
    )]
    fn session_feather_paths_reject_unrecognized_layouts(
        #[case] path: &str,
        #[case] expected: &str,
    ) {
        let error =
            catalog_data_type_from_session_feather_path(path, Environment::Backtest, "run-1")
                .unwrap_err();

        assert_eq!(error.to_string(), expected);
        assert_eq!(
            identifier_from_session_feather_path(path, Environment::Backtest, "run-1"),
            None
        );
    }

    #[rstest]
    fn session_feather_paths_recover_type_and_identifier_with_backslashes() {
        let path = r"backtest\run-1\quotes\EURUSD.SIM\0001.feather";
        assert_eq!(
            catalog_data_type_from_session_feather_path(path, Environment::Backtest, "run-1")
                .unwrap(),
            CatalogDataType::from(NautilusDataType::QuoteTick),
        );
        assert_eq!(
            identifier_from_session_feather_path(path, Environment::Backtest, "run-1").as_deref(),
            Some("EURUSD.SIM"),
        );
    }
}
