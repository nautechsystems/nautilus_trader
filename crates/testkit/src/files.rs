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

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fmt::Display,
    fs::{File, remove_file},
    io::{BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    thread::sleep,
    time::Duration,
};

use anyhow::Context;
use aws_lc_rs::digest;
use nautilus_core::hex;
use nautilus_network::{
    http::{HttpClient, HttpResponseStream, create_standard_nautilus_headers},
    retry::{RetryConfig, RetryManager},
};
use parking_lot::Mutex;
use rand::{RngExt, rng};
use serde_json::Value;

static LARGE_CHECKSUMS_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug)]
enum DownloadError {
    Retryable(String),
    NonRetryable(String),
}

impl Display for DownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Retryable(msg) => write!(f, "Retryable error: {msg}"),
            Self::NonRetryable(msg) => write!(f, "Non-retryable error: {msg}"),
        }
    }
}

impl std::error::Error for DownloadError {}

/// Downloads missing large test fixtures and verifies every file against the checksum manifest.
///
/// Replaces cached files whose checksums differ. The manifest remains unchanged.
///
/// # Errors
///
/// Returns an error if the manifest cannot be read, a download fails, or a checksum differs.
pub fn prepare_test_data() -> anyhow::Result<()> {
    let checksums = crate::common::get_test_data_large_checksums_filepath();
    let manifest: BTreeMap<String, String> =
        serde_json::from_reader(BufReader::new(File::open(&checksums)?))?;
    let directory = nautilus_core::paths::get_test_data_path().join("large");

    for filename in manifest.keys() {
        let filepath = directory.join(filename);
        let url = format!("https://test-data.nautechsystems.io/large/{filename}");
        prepare_test_data_file(&filepath, &url, &checksums)?;
    }
    Ok(())
}

fn prepare_test_data_file(filepath: &Path, url: &str, checksums: &Path) -> anyhow::Result<()> {
    if filepath.exists() {
        if verify_sha256_checksum(filepath, checksums)? {
            return Ok(());
        }
        remove_file(filepath)?;
    }

    if matches!(
        download_and_verify_file(filepath, url, checksums, 30, None)?,
        DownloadVerification::Mismatch(_)
    ) {
        anyhow::bail!("Checksum mismatch for {}", filepath.display());
    }
    Ok(())
}

/// Ensures that a file exists at the specified path by downloading it if necessary.
///
/// If the file already exists, it checks the integrity of the file using a SHA-256 checksum
/// from the optional `checksums` file. If the checksum is valid, the function exits early. If
/// the checksum is invalid or missing, the function updates the checksums file with the correct
/// hash for the existing file without redownloading it.
///
/// If the file does not exist, it downloads the file from the specified `url`. When a
/// `checksums` file is provided, the download is verified before moving it to `filepath`, and a
/// missing entry counts as a mismatch. On a checksum mismatch, it retries the download once.
/// A download that fails verification or errors never reaches `filepath`, and downloads never
/// update the checksums file.
///
/// The `timeout_secs` parameter sets the timeout in seconds for response headers and each body
/// read (defaults to 30 seconds when `None`).
///
/// # Errors
///
/// Returns an error if:
/// - The HTTP request cannot be sent or returns a non-success status code.
/// - Any I/O operation fails during file creation, reading, or writing.
/// - Checksum verification or JSON parsing fails.
pub fn ensure_file_exists_or_download_http(
    filepath: &Path,
    url: &str,
    checksums: Option<&Path>,
    timeout_secs: Option<u64>,
) -> anyhow::Result<()> {
    ensure_file_exists_or_download_http_with_config(
        filepath,
        url,
        checksums,
        timeout_secs.unwrap_or(30),
        None,
        None,
    )
}

/// Ensures that a file exists at the specified path by downloading it if necessary, with a custom timeout.
///
/// See [`ensure_file_exists_or_download_http`] for local-file and download checksum behavior.
///
/// # Errors
///
/// Returns an error if:
/// - The HTTP request cannot be sent or returns a non-success status code after retries.
/// - Any I/O operation fails during file creation, reading, or writing.
/// - Checksum verification or JSON parsing fails.
pub fn ensure_file_exists_or_download_http_with_timeout(
    filepath: &Path,
    url: &str,
    checksums: Option<&Path>,
    timeout_secs: u64,
) -> anyhow::Result<()> {
    ensure_file_exists_or_download_http_with_config(
        filepath,
        url,
        checksums,
        timeout_secs,
        None,
        None,
    )
}

/// Ensures that a file exists at the specified path by downloading it if necessary,
/// with custom timeout, retry config, and initial jitter delay.
///
/// See [`ensure_file_exists_or_download_http`] for local-file and download checksum behavior.
///
/// # Parameters
///
/// - `filepath`: The path where the file should exist.
/// - `url`: The URL to download from if the file doesn't exist.
/// - `checksums`: Optional path to checksums file for verification.
/// - `timeout_secs`: Timeout in seconds for response headers and each body read.
/// - `retry_config`: Optional retry configuration. Defaults retry up to five times without a total deadline.
/// - `initial_jitter_ms`: Optional initial jitter delay in milliseconds before download (defaults to 100-600ms if None).
///
/// # Errors
///
/// Returns an error if:
/// - The HTTP request cannot be sent or returns a non-success status code after retries.
/// - Any I/O operation fails during file creation, reading, or writing.
/// - Checksum verification or JSON parsing fails.
/// - A download is required and the retry configuration is invalid.
pub fn ensure_file_exists_or_download_http_with_config(
    filepath: &Path,
    url: &str,
    checksums: Option<&Path>,
    timeout_secs: u64,
    retry_config: Option<RetryConfig>,
    initial_jitter_ms: Option<u64>,
) -> anyhow::Result<()> {
    // Local/cached file path: accept the file if it exists, updating the
    // checksum record when it differs (e.g. after local regeneration).
    // This is intentionally lenient - download verification below is strict.
    if filepath.exists() {
        println!("File already exists (local/cached): {}", filepath.display());

        let Some(checksums_file) = checksums else {
            return Ok(());
        };

        let _guard = LARGE_CHECKSUMS_LOCK.lock();

        if verify_sha256_checksum(filepath, checksums_file)? {
            println!("Checksum verified");
            return Ok(());
        }

        let new_checksum = calculate_sha256(filepath)?;
        println!("Updating checksum for local file: {new_checksum}");
        return update_sha256_checksums(filepath, checksums_file, &new_checksum);
    }

    // Add a small random delay to avoid bursting the remote server when
    // many downloads start concurrently. Can be disabled by passing Some(0).
    let jitter_ms = initial_jitter_ms.unwrap_or_else(|| rng().random_range(100..=600));
    if jitter_ms > 0 {
        sleep(Duration::from_millis(jitter_ms));
    }

    let Some(checksums_file) = checksums else {
        return download_file(filepath, url, timeout_secs, retry_config);
    };

    // Verify checksum on the staged file before publishing to `filepath`; retry once on mismatch
    let DownloadVerification::Mismatch(actual) = download_and_verify_file(
        filepath,
        url,
        checksums_file,
        timeout_secs,
        retry_config.clone(),
    )?
    else {
        return Ok(());
    };

    println!("Checksum mismatch after download (calculated {actual}), retrying...");

    if let DownloadVerification::Mismatch(actual) =
        download_and_verify_file(filepath, url, checksums_file, timeout_secs, retry_config)?
    {
        anyhow::bail!(
            "Checksum mismatch after retry for {} (calculated {actual})",
            filepath.file_name().unwrap_or_default().display(),
        );
    }

    Ok(())
}

enum DownloadVerification {
    Verified,
    Mismatch(String),
}

fn download_file(
    filepath: &Path,
    url: &str,
    timeout_secs: u64,
    retry_config: Option<RetryConfig>,
) -> anyhow::Result<()> {
    let partial_path = download_to_partial(filepath, url, timeout_secs, retry_config)?;
    publish_partial(&partial_path, filepath)
}

fn download_and_verify_file(
    filepath: &Path,
    url: &str,
    checksums: &Path,
    timeout_secs: u64,
    retry_config: Option<RetryConfig>,
) -> anyhow::Result<DownloadVerification> {
    let partial_path = download_to_partial(filepath, url, timeout_secs, retry_config)?;
    let result = verify_and_publish_partial(&partial_path, filepath, checksums);

    if !matches!(result, Ok(DownloadVerification::Verified)) {
        let _ = remove_file(&partial_path);
    }

    result
}

fn verify_and_publish_partial(
    partial_path: &Path,
    filepath: &Path,
    checksums: &Path,
) -> anyhow::Result<DownloadVerification> {
    let _guard = LARGE_CHECKSUMS_LOCK.lock();

    let expected_hash = expected_sha256_checksum(filepath, checksums)?;
    let actual = calculate_sha256(partial_path)?;
    if expected_hash.as_deref() == Some(actual.as_str()) {
        publish_partial(partial_path, filepath)?;
        return Ok(DownloadVerification::Verified);
    }

    Ok(DownloadVerification::Mismatch(actual))
}

fn publish_partial(partial_path: &Path, filepath: &Path) -> anyhow::Result<()> {
    if let Err(e) = std::fs::rename(partial_path, filepath) {
        let _ = remove_file(partial_path);
        anyhow::bail!(
            "rename {} -> {} failed: {e}",
            partial_path.display(),
            filepath.display(),
        );
    }

    println!("File downloaded to {}", filepath.display());
    Ok(())
}

fn download_to_partial(
    filepath: &Path,
    url: &str,
    timeout_secs: u64,
    retry_config: Option<RetryConfig>,
) -> anyhow::Result<PathBuf> {
    // Validate HTTPS for security in production builds,
    // HTTP is intentionally allowed in test builds for local test servers (127.0.0.1),
    // CodeQL flags this as "non-https-url" but it's a deliberate design choice for testkit.
    #[cfg(not(test))]
    if !url.starts_with("https://") {
        anyhow::bail!("URL must use HTTPS protocol for security: {url}");
    }

    println!("Downloading file from {url} to {}", filepath.display());

    if let Some(parent) = filepath.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let client = HttpClient::builder()
        .headers(create_standard_nautilus_headers().into_iter().collect())
        .build()?;
    let timeout = Duration::from_secs(timeout_secs);

    let cfg = retry_config.unwrap_or(RetryConfig {
        max_retries: 5,
        initial_delay_ms: 1_000,
        max_delay_ms: 10_000,
        backoff_factor: 2.0,
        jitter_ms: 1_000,
        operation_timeout_ms: None,
        immediate_first: false,
        max_elapsed_ms: None,
    });

    remove_stale_partials(filepath);
    let partial_path = partial_path_for(filepath);

    let op = || async {
        // Discard any leftover partial from a prior attempt before writing
        let _ = remove_file(&partial_path);

        match async {
            Ok::<_, anyhow::Error>(
                tokio::time::timeout(timeout, client.get_stream(url.to_owned())).await??,
            )
        }
        .await
        {
            Ok(mut response) => {
                let status = response.status();
                if status.is_success() {
                    store_response_body(&mut response, timeout, &partial_path).await
                } else if status.is_server_error()
                    || status.as_u16() == 429
                    || status.as_u16() == 408
                {
                    println!("HTTP error {status}, retrying...");
                    Err(DownloadError::Retryable(format!("HTTP {status}")))
                } else {
                    // Preserve existing error text used by tests
                    Err(DownloadError::NonRetryable(format!(
                        "Client error: HTTP {status}"
                    )))
                }
            }
            Err(e) => {
                println!("Request failed: {e}");
                Err(DownloadError::Retryable(e.to_string()))
            }
        }
    };

    let should_retry = |e: &DownloadError| matches!(e, DownloadError::Retryable(_));

    let manager = RetryManager::new(cfg);

    let result = runtime.block_on(
        manager
            .invocation("download_file", op, should_retry, |e| {
                DownloadError::Retryable(e.to_string())
            })
            .execute(),
    );

    if let Err(e) = result {
        let _ = remove_file(&partial_path);
        anyhow::bail!("{e}");
    }

    Ok(partial_path)
}

// Stream errors are transient (Retryable), local write errors like disk full are not
async fn store_response_body(
    response: &mut HttpResponseStream,
    timeout: Duration,
    partial_path: &Path,
) -> Result<(), DownloadError> {
    let mut out =
        File::create(partial_path).map_err(|e| DownloadError::NonRetryable(e.to_string()))?;

    let copied = async {
        while let Some(chunk) = tokio::time::timeout(timeout, response.chunk())
            .await
            .map_err(|e| DownloadError::Retryable(format!("body stream error: {e}")))?
            .map_err(|e| DownloadError::Retryable(format!("body stream error: {e}")))?
        {
            out.write_all(&chunk).map_err(|e| {
                DownloadError::NonRetryable(format!("write {} failed: {e}", partial_path.display()))
            })?;
        }

        // Persist before the rename makes the file visible at `filepath`
        out.sync_all().map_err(|e| {
            DownloadError::NonRetryable(format!("sync {} failed: {e}", partial_path.display()))
        })
    }
    .await;

    drop(out);

    if let Err(e) = copied {
        let _ = remove_file(partial_path);
        return Err(e);
    }

    Ok(())
}

// Active downloads keep writing and time out well within this age, so old partials are orphaned
fn remove_stale_partials(filepath: &Path) {
    const STALE_PARTIAL_AGE: Duration = Duration::from_secs(3600);

    let (Some(parent), Some(file_name)) = (filepath.parent(), filepath.file_name()) else {
        return;
    };

    // A bare file name has an empty parent, which names the current directory
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };

    let prefix = format!("{}.partial.", file_name.to_string_lossy());

    let entries = match std::fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(e) => {
            println!(
                "Failed to scan {} for stale partial downloads: {e}",
                parent.display()
            );
            return;
        }
    };

    for entry in entries.flatten() {
        let name = entry.file_name();

        let Some(suffix) = name.to_str().and_then(|name| name.strip_prefix(&prefix)) else {
            continue;
        };

        // Only names produced by `partial_path_for`: `<pid>.<nanos>`
        let is_partial_name = suffix.split_once('.').is_some_and(|(pid, nanos)| {
            pid.parse::<u32>().is_ok() && nanos.parse::<u128>().is_ok()
        });

        if !is_partial_name {
            continue;
        }

        let is_stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= STALE_PARTIAL_AGE);

        if !is_stale {
            continue;
        }

        let path = entry.path();
        match remove_file(&path) {
            Ok(()) => println!("Removed stale partial download {}", path.display()),
            Err(e) => println!(
                "Failed to remove stale partial download {}: {e}",
                path.display()
            ),
        }
    }
}

fn partial_path_for(filepath: &Path) -> PathBuf {
    // Suffix with pid + nanos so the staging path is unique per invocation,
    // preventing collision with a real user file or another concurrent downloader.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut p: OsString = filepath.as_os_str().to_owned();
    p.push(format!(".partial.{}.{}", std::process::id(), nanos));
    PathBuf::from(p)
}

fn calculate_sha256(filepath: &Path) -> anyhow::Result<String> {
    let mut file = File::open(filepath)?;
    let mut ctx = digest::Context::new(&digest::SHA256);
    let mut buffer = [0_u8; 4096];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        ctx.update(&buffer[..count]);
    }

    let digest = ctx.finish();
    Ok(hex::encode(digest.as_ref()))
}

fn verify_sha256_checksum(filepath: &Path, checksums: &Path) -> anyhow::Result<bool> {
    let Some(expected_hash) = expected_sha256_checksum(filepath, checksums)? else {
        return Ok(false);
    };

    let calculated_checksum = calculate_sha256(filepath)?;
    Ok(expected_hash == calculated_checksum)
}

fn expected_sha256_checksum(filepath: &Path, checksums: &Path) -> anyhow::Result<Option<String>> {
    let manifest = read_checksums_manifest(checksums)?;

    let filename = checksum_key(filepath)?;

    let Some(expected_checksum) = manifest.get(filename) else {
        return Ok(None);
    };

    let expected_checksum_str = expected_checksum.as_str().with_context(|| {
        format!(
            "checksum for {filename} in {} is not a string",
            checksums.display()
        )
    })?;

    let expected_hash = expected_checksum_str
        .strip_prefix("sha256:")
        .unwrap_or(expected_checksum_str);
    Ok(Some(expected_hash.to_owned()))
}

fn update_sha256_checksums(
    filepath: &Path,
    checksums_file: &Path,
    new_checksum: &str,
) -> anyhow::Result<()> {
    let mut checksums_map = if checksums_file.exists() {
        read_checksums_manifest(checksums_file)?
    } else {
        serde_json::Map::new()
    };

    // Add or update the checksum
    let filename = checksum_key(filepath)?.to_string();
    let prefixed_checksum = format!("sha256:{new_checksum}");
    checksums_map.insert(filename, Value::String(prefixed_checksum));

    // Replace via a synced sibling file so a crash or full disk never truncates the manifest
    let temp_path = partial_path_for(checksums_file);
    let result = write_checksums(&temp_path, &Value::Object(checksums_map))
        .and_then(|()| std::fs::rename(&temp_path, checksums_file).map_err(Into::into));

    if result.is_err() {
        let _ = remove_file(&temp_path);
    }

    result
}

fn read_checksums_manifest(checksums: &Path) -> anyhow::Result<serde_json::Map<String, Value>> {
    let file = File::open(checksums)?;
    let reader = BufReader::new(file);
    match serde_json::from_reader(reader)? {
        Value::Object(map) => Ok(map),
        _ => anyhow::bail!(
            "checksums file {} is not a JSON object",
            checksums.display()
        ),
    }
}

fn write_checksums(path: &Path, checksums: &Value) -> anyhow::Result<()> {
    let mut writer = BufWriter::new(File::create(path)?);
    serde_json::to_writer_pretty(&mut writer, checksums)?;
    writer.into_inner()?.sync_all()?;
    Ok(())
}

fn checksum_key(filepath: &Path) -> anyhow::Result<&str> {
    filepath
        .file_name()
        .and_then(|name| name.to_str())
        .with_context(|| format!("no UTF-8 file name in {}", filepath.display()))
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        io::{BufWriter, Write},
        net::SocketAddr,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use axum::{
        Router,
        http::{HeaderMap, StatusCode},
        routing::get,
        serve,
    };
    use nautilus_core::consts::NAUTILUS_USER_AGENT;
    use rstest::*;
    use serde_json::{json, to_writer};
    use tempfile::TempDir;
    #[cfg(unix)]
    use tokio::net::unix::pipe;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        task,
        time::{Duration, sleep},
    };

    use super::*;

    /// Creates a fast, deterministic retry config for tests.
    /// Uses very short delays to make tests run quickly without introducing flakiness.
    fn test_retry_config() -> RetryConfig {
        RetryConfig {
            max_retries: 5,
            initial_delay_ms: 10,
            max_delay_ms: 50,
            backoff_factor: 2.0,
            jitter_ms: 5,
            operation_timeout_ms: Some(500),
            immediate_first: false,
            max_elapsed_ms: Some(2000),
        }
    }

    async fn setup_test_server(
        server_content: Option<String>,
        status_code: StatusCode,
    ) -> SocketAddr {
        let server_content = Arc::new(server_content);
        let server_content_clone = server_content.clone();
        let app = Router::new().route(
            "/testfile.txt",
            get(move || {
                let server_content = server_content_clone.clone();
                async move {
                    let response_body = match &*server_content {
                        Some(content) => content.clone(),
                        None => "File not found".to_string(),
                    };
                    (status_code, response_body)
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = serve(listener, app);

        task::spawn(async move {
            if let Err(e) = server.await {
                eprintln!("server error: {e}");
            }
        });

        addr
    }

    #[rstest]
    #[case::missing(None, "verified fixture", true)]
    #[case::cached(Some("verified fixture"), "verified fixture", true)]
    #[case::stale_cached(Some("stale fixture"), "verified fixture", true)]
    #[case::corrupt_download(None, "corrupt download", false)]
    #[tokio::test]
    async fn test_prepare_test_data_file(
        #[case] cached: Option<&str>,
        #[case] downloaded: &str,
        #[case] valid: bool,
    ) {
        let temp_dir = TempDir::new().unwrap();
        let filepath = temp_dir.path().join("testfile.txt");
        let checksums = temp_dir.path().join("checksums.json");
        let content = "verified fixture";
        let manifest = serde_json::to_vec(&json!({
            "testfile.txt": format!("sha256:{}", calculate_sha256_bytes(content.as_bytes()))
        }))
        .unwrap();
        fs::write(&checksums, &manifest).unwrap();
        if let Some(cached) = cached {
            fs::write(&filepath, cached).unwrap();
        }

        let url = if cached == Some(content) {
            "http://127.0.0.1:0/testfile.txt".to_string()
        } else {
            let addr = setup_test_server(Some(downloaded.to_string()), StatusCode::OK).await;
            format!("http://{addr}/testfile.txt")
        };
        let filepath_clone = filepath.clone();
        let checksums_clone = checksums.clone();
        let result = tokio::task::spawn_blocking(move || {
            prepare_test_data_file(&filepath_clone, &url, &checksums_clone)
        })
        .await
        .unwrap();

        if valid {
            result.unwrap();
            assert_eq!(fs::read_to_string(&filepath).unwrap(), content);
        } else {
            assert_eq!(
                result.unwrap_err().to_string(),
                format!("Checksum mismatch for {}", filepath.display()),
            );
            assert!(!filepath.exists());
            assert_eq!(count_partial_siblings(&filepath), 0);
        }
        assert_eq!(fs::read(&checksums).unwrap(), manifest);
    }

    #[tokio::test]
    async fn test_file_already_exists() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("testfile.txt");
        fs::write(&file_path, "Existing file content").unwrap();

        let url = "http://example.com/testfile.txt".to_string();
        let result = ensure_file_exists_or_download_http(&file_path, &url, None, Some(5));

        assert!(result.is_ok());
        let content = fs::read_to_string(&file_path).unwrap();
        assert_eq!(content, "Existing file content");
    }

    #[rstest]
    fn test_existing_file_updates_stale_checksum() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("testfile.txt");
        let checksums_path = temp_dir.path().join("checksums.json");
        fs::write(&file_path, "Regenerated content").unwrap();
        fs::write(&checksums_path, r#"{"testfile.txt": "sha256:stale"}"#).unwrap();

        ensure_file_exists_or_download_http(
            &file_path,
            "http://example.com/testfile.txt",
            Some(&checksums_path),
            Some(5),
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(&file_path).unwrap(),
            "Regenerated content"
        );
        assert!(verify_sha256_checksum(&file_path, &checksums_path).unwrap());
    }

    #[tokio::test]
    async fn test_download_file_success() {
        let temp_dir = TempDir::new().unwrap();
        let filepath = temp_dir.path().join("testfile.txt");
        let filepath_clone = filepath.clone();

        let server_content = "Server file content".to_string();
        let status_code = StatusCode::OK;
        let addr = setup_test_server(Some(server_content.clone()), status_code).await;
        let url = format!("http://{addr}/testfile.txt");

        let result = tokio::task::spawn_blocking(move || {
            ensure_file_exists_or_download_http_with_config(
                &filepath_clone,
                &url,
                None,
                5,
                Some(test_retry_config()),
                Some(0),
            )
        })
        .await
        .unwrap();

        assert!(result.is_ok());
        let content = fs::read_to_string(&filepath).unwrap();
        assert_eq!(content, server_content);
    }

    #[tokio::test]
    async fn test_download_file_not_found() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("testfile.txt");

        let server_content = None;
        let status_code = StatusCode::NOT_FOUND;
        let addr = setup_test_server(server_content, status_code).await;
        let url = format!("http://{addr}/testfile.txt");

        let result = tokio::task::spawn_blocking(move || {
            ensure_file_exists_or_download_http_with_config(
                &file_path,
                &url,
                None,
                1,
                Some(test_retry_config()),
                Some(0),
            )
        })
        .await
        .unwrap();

        assert!(result.is_err());
        let err_msg = format!("{}", result.unwrap_err());
        assert!(
            err_msg.contains("Client error: HTTP"),
            "Unexpected error message: {err_msg}"
        );
    }

    #[tokio::test]
    async fn test_network_error() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("testfile.txt");

        // Use an unreachable address to simulate a network error
        let url = "http://127.0.0.1:0/testfile.txt".to_string();

        let result = tokio::task::spawn_blocking(move || {
            ensure_file_exists_or_download_http_with_config(
                &file_path,
                &url,
                None,
                2,
                Some(test_retry_config()),
                Some(0),
            )
        })
        .await
        .unwrap();

        assert!(result.is_err());
        let err_msg = format!("{}", result.unwrap_err());
        assert!(
            err_msg.contains("error"),
            "Unexpected error message: {err_msg}"
        );
    }

    #[tokio::test]
    async fn test_retry_then_success_on_500() {
        let temp_dir = TempDir::new().unwrap();
        let filepath = temp_dir.path().join("testfile.txt");
        let filepath_clone = filepath.clone();

        let counter = Arc::new(AtomicUsize::new(0));
        let counter_clone = counter.clone();

        let app = Router::new().route(
            "/testfile.txt",
            get(move || {
                let c = counter_clone.clone();
                async move {
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    if n < 2 {
                        (StatusCode::INTERNAL_SERVER_ERROR, "temporary error")
                    } else {
                        (StatusCode::OK, "eventual success")
                    }
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = serve(listener, app);
        task::spawn(async move {
            let _ = server.await;
        });

        let url = format!("http://{addr}/testfile.txt");

        let result = tokio::task::spawn_blocking(move || {
            ensure_file_exists_or_download_http_with_config(
                &filepath_clone,
                &url,
                None,
                5,
                Some(test_retry_config()),
                Some(0),
            )
        })
        .await
        .unwrap();

        assert!(result.is_ok());
        let content = std::fs::read_to_string(&filepath).unwrap();
        assert_eq!(content, "eventual success");
        assert!(counter.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn test_retry_then_success_on_429() {
        let temp_dir = TempDir::new().unwrap();
        let filepath = temp_dir.path().join("testfile.txt");
        let filepath_clone = filepath.clone();

        let counter = Arc::new(AtomicUsize::new(0));
        let counter_clone = counter.clone();

        let app = Router::new().route(
            "/testfile.txt",
            get(move || {
                let c = counter_clone.clone();
                async move {
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    if n < 1 {
                        (StatusCode::TOO_MANY_REQUESTS, "rate limited")
                    } else {
                        (StatusCode::OK, "ok after retry")
                    }
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = serve(listener, app);
        task::spawn(async move {
            let _ = server.await;
        });

        let url = format!("http://{addr}/testfile.txt");

        let result = tokio::task::spawn_blocking(move || {
            ensure_file_exists_or_download_http_with_config(
                &filepath_clone,
                &url,
                None,
                5,
                Some(test_retry_config()),
                Some(0),
            )
        })
        .await
        .unwrap();

        assert!(result.is_ok());
        let content = std::fs::read_to_string(&filepath).unwrap();
        assert_eq!(content, "ok after retry");
        assert!(counter.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn test_no_retry_on_404() {
        let temp_dir = TempDir::new().unwrap();
        let filepath = temp_dir.path().join("testfile.txt");
        let filepath_clone = filepath.clone();

        let counter = Arc::new(AtomicUsize::new(0));
        let counter_clone = counter.clone();

        let app = Router::new().route(
            "/testfile.txt",
            get(move || {
                let c = counter_clone.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::NOT_FOUND, "missing")
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = serve(listener, app);
        task::spawn(async move {
            let _ = server.await;
        });

        let url = format!("http://{addr}/testfile.txt");

        let result = tokio::task::spawn_blocking(move || {
            ensure_file_exists_or_download_http_with_config(
                &filepath_clone,
                &url,
                None,
                5,
                Some(test_retry_config()),
                Some(0),
            )
        })
        .await
        .unwrap();

        assert!(result.is_err());
        assert_eq!(counter.load(Ordering::SeqCst), 1, "should not retry on 404");
    }

    #[tokio::test]
    async fn test_checksum_mismatch_retry_then_success() {
        let temp_dir = TempDir::new().unwrap();
        let filepath = temp_dir.path().join("testfile.txt");
        let filepath_clone = filepath.clone();

        let good_content = "correct content";
        let good_checksum = calculate_sha256_bytes(good_content.as_bytes());

        let checksums_path = temp_dir.path().join("checksums.json");
        let checksums_data = json!({
            "testfile.txt": format!("sha256:{good_checksum}")
        });
        let checksums_file = File::create(&checksums_path).unwrap();
        to_writer(BufWriter::new(checksums_file), &checksums_data).unwrap();
        let checksums_clone = checksums_path.clone();

        // First request returns corrupt data, second returns correct data
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_clone = counter.clone();

        let app = Router::new().route(
            "/testfile.txt",
            get(move || {
                let c = counter_clone.clone();
                async move {
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        (StatusCode::OK, "corrupt data")
                    } else {
                        (StatusCode::OK, "correct content")
                    }
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = serve(listener, app);
        task::spawn(async move {
            let _ = server.await;
        });

        let url = format!("http://{addr}/testfile.txt");

        let result = tokio::task::spawn_blocking(move || {
            ensure_file_exists_or_download_http_with_config(
                &filepath_clone,
                &url,
                Some(&checksums_clone),
                5,
                Some(test_retry_config()),
                Some(0),
            )
        })
        .await
        .unwrap();

        assert!(result.is_ok());
        let content = fs::read_to_string(&filepath).unwrap();
        assert_eq!(content, good_content);
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_checksum_mismatch_retry_then_fail() {
        let temp_dir = TempDir::new().unwrap();
        let filepath = temp_dir.path().join("testfile.txt");
        let filepath_clone = filepath.clone();

        // Checksum for content that the server will never return
        let checksums_path = temp_dir.path().join("checksums.json");
        let checksums_data = json!({
            "testfile.txt": "sha256:0000000000000000000000000000000000000000000000000000000000000000"
        });
        let checksums_file = File::create(&checksums_path).unwrap();
        to_writer(BufWriter::new(checksums_file), &checksums_data).unwrap();
        let checksums_clone = checksums_path.clone();

        let counter = Arc::new(AtomicUsize::new(0));
        let counter_clone = counter.clone();

        let app = Router::new().route(
            "/testfile.txt",
            get(move |headers: HeaderMap| {
                assert_eq!(headers["user-agent"], NAUTILUS_USER_AGENT);
                let c = counter_clone.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::OK, "always wrong content")
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = serve(listener, app);
        task::spawn(async move {
            let _ = server.await;
        });

        let url = format!("http://{addr}/testfile.txt");

        let result = tokio::task::spawn_blocking(move || {
            ensure_file_exists_or_download_http_with_config(
                &filepath_clone,
                &url,
                Some(&checksums_clone),
                5,
                Some(test_retry_config()),
                Some(0),
            )
        })
        .await
        .unwrap();

        assert!(result.is_err());
        let err_msg = format!("{}", result.unwrap_err());
        assert!(err_msg.contains("Checksum mismatch after retry"));
        assert_eq!(
            counter.load(Ordering::SeqCst),
            2,
            "should download exactly twice"
        );
        assert!(!filepath.exists(), "corrupt file should be cleaned up");
        assert_eq!(count_partial_siblings(&filepath), 0);
    }

    #[tokio::test]
    async fn test_invalid_manifest_download_does_not_trust_unverified_file() {
        let temp_dir = TempDir::new().unwrap();
        let filepath = temp_dir.path().join("testfile.txt");
        let checksums_path = temp_dir.path().join("checksums.json");
        fs::write(&checksums_path, "{invalid json").unwrap();

        let addr = setup_test_server(Some("corrupt download".to_string()), StatusCode::OK).await;
        let url = format!("http://{addr}/testfile.txt");

        let filepath_clone = filepath.clone();
        let checksums_clone = checksums_path.clone();
        let url_clone = url.clone();

        let first_result = tokio::task::spawn_blocking(move || {
            ensure_file_exists_or_download_http_with_config(
                &filepath_clone,
                &url_clone,
                Some(&checksums_clone),
                5,
                Some(test_retry_config()),
                Some(0),
            )
        })
        .await
        .unwrap();

        let first_err = first_result.unwrap_err().to_string();
        assert!(
            first_err.contains("key must be a string"),
            "Unexpected error message: {first_err}",
        );
        assert!(!filepath.exists());
        assert_eq!(count_partial_siblings(&filepath), 0);

        let expected_hash = calculate_sha256_bytes(b"expected content");
        let valid_manifest =
            serde_json::to_string(&json!({"testfile.txt": format!("sha256:{expected_hash}")}))
                .unwrap();
        fs::write(&checksums_path, &valid_manifest).unwrap();

        let filepath_clone = filepath.clone();
        let checksums_clone = checksums_path.clone();

        let second_result = tokio::task::spawn_blocking(move || {
            ensure_file_exists_or_download_http_with_config(
                &filepath_clone,
                &url,
                Some(&checksums_clone),
                5,
                Some(test_retry_config()),
                Some(0),
            )
        })
        .await
        .unwrap();

        let second_err = second_result.unwrap_err().to_string();
        assert!(
            second_err.contains("Checksum mismatch after retry"),
            "Unexpected error message: {second_err}",
        );
        assert!(!filepath.exists());
        assert_eq!(count_partial_siblings(&filepath), 0);
        assert_eq!(fs::read_to_string(&checksums_path).unwrap(), valid_manifest);
    }

    #[tokio::test]
    async fn test_invalid_manifest_after_retry_download_does_not_trust_unverified_file() {
        let temp_dir = TempDir::new().unwrap();
        let filepath = temp_dir.path().join("testfile.txt");
        let checksums_path = temp_dir.path().join("checksums.json");
        let expected_hash = calculate_sha256_bytes(b"expected content");
        let valid_manifest =
            serde_json::to_string(&json!({"testfile.txt": format!("sha256:{expected_hash}")}))
                .unwrap();
        fs::write(&checksums_path, &valid_manifest).unwrap();

        let counter = Arc::new(AtomicUsize::new(0));
        let counter_clone = counter.clone();
        let checksums_for_server = checksums_path.clone();

        let app = Router::new().route(
            "/testfile.txt",
            get(move || {
                let c = counter_clone.clone();
                let checksums_for_server = checksums_for_server.clone();

                async move {
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    if n == 1 {
                        // Corrupt the manifest right before the retry verification runs
                        fs::write(&checksums_for_server, "{invalid json").unwrap();
                    }

                    (StatusCode::OK, "corrupt download")
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = serve(listener, app);

        task::spawn(async move {
            let _ = server.await;
        });

        let url = format!("http://{addr}/testfile.txt");
        let filepath_clone = filepath.clone();
        let checksums_clone = checksums_path.clone();
        let url_clone = url.clone();

        let first_result = tokio::task::spawn_blocking(move || {
            ensure_file_exists_or_download_http_with_config(
                &filepath_clone,
                &url_clone,
                Some(&checksums_clone),
                5,
                Some(test_retry_config()),
                Some(0),
            )
        })
        .await
        .unwrap();

        let first_err = first_result.unwrap_err().to_string();
        assert!(
            first_err.contains("key must be a string"),
            "Unexpected error message: {first_err}",
        );
        assert_eq!(counter.load(Ordering::SeqCst), 2);
        assert!(!filepath.exists());
        assert_eq!(count_partial_siblings(&filepath), 0);

        // Restoring the manifest must not accept the failed retry download or overwrite the hash
        fs::write(&checksums_path, &valid_manifest).unwrap();

        let filepath_clone = filepath.clone();
        let checksums_clone = checksums_path.clone();

        let second_result = tokio::task::spawn_blocking(move || {
            ensure_file_exists_or_download_http_with_config(
                &filepath_clone,
                &url,
                Some(&checksums_clone),
                5,
                Some(test_retry_config()),
                Some(0),
            )
        })
        .await
        .unwrap();

        let second_err = second_result.unwrap_err().to_string();
        assert!(
            second_err.contains("Checksum mismatch after retry"),
            "Unexpected error message: {second_err}",
        );
        assert!(!filepath.exists());
        assert_eq!(count_partial_siblings(&filepath), 0);
        assert_eq!(fs::read_to_string(&checksums_path).unwrap(), valid_manifest);
    }

    #[tokio::test]
    async fn test_interrupted_download_partial_is_not_trusted_on_next_call() {
        let temp_dir = TempDir::new().unwrap();
        let filepath = temp_dir.path().join("testfile.txt");
        let checksums_path = temp_dir.path().join("checksums.json");
        let expected_hash = calculate_sha256_bytes(b"expected content");
        let valid_manifest =
            serde_json::to_string(&json!({"testfile.txt": format!("sha256:{expected_hash}")}))
                .unwrap();
        fs::write(&checksums_path, &valid_manifest).unwrap();

        let addr = setup_test_server(Some("corrupt download".to_string()), StatusCode::OK).await;
        let url = format!("http://{addr}/testfile.txt");

        // Stop right after staging the download, before verification or publish runs
        let filepath_clone = filepath.clone();
        let url_clone = url.clone();

        let partial_path = tokio::task::spawn_blocking(move || {
            download_to_partial(&filepath_clone, &url_clone, 5, Some(test_retry_config()))
        })
        .await
        .unwrap()
        .unwrap();

        assert!(partial_path.exists());
        assert!(!filepath.exists());

        let filepath_clone = filepath.clone();
        let checksums_clone = checksums_path.clone();

        let result = tokio::task::spawn_blocking(move || {
            ensure_file_exists_or_download_http_with_config(
                &filepath_clone,
                &url,
                Some(&checksums_clone),
                5,
                Some(test_retry_config()),
                Some(0),
            )
        })
        .await
        .unwrap();

        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("Checksum mismatch after retry"),
            "Unexpected error message: {err}",
        );
        assert!(!filepath.exists());
        assert_eq!(fs::read_to_string(&checksums_path).unwrap(), valid_manifest);
    }

    #[cfg(unix)]
    async fn release_fifo_and_join(
        checksums_path: &Path,
        download: &mut task::JoinHandle<anyhow::Result<()>>,
    ) -> anyhow::Result<()> {
        // Rename atomically so future opens get NotFound while any blocked reader stays reachable
        let retired_fifo = checksums_path.with_extension("retired");
        let _ = fs::rename(checksums_path, &retired_fifo);
        let mut poll = tokio::time::interval(Duration::from_millis(10));

        loop {
            tokio::select! {
                outcome = &mut *download => return outcome.unwrap(),
                _ = poll.tick() => {
                    let _ = pipe::OpenOptions::new().open_sender(&retired_fifo);
                }
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_destination_stays_absent_during_checksum_verification() {
        let temp_dir = TempDir::new().unwrap();
        let filepath = temp_dir.path().join("testfile.txt");
        let checksums_path = temp_dir.path().join("checksums.json");

        let status = std::process::Command::new("mkfifo")
            .arg(&checksums_path)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed with status {status}");

        let body = "verified content";
        let expected_hash = calculate_sha256_bytes(body.as_bytes());
        let valid_manifest =
            serde_json::to_string(&json!({"testfile.txt": format!("sha256:{expected_hash}")}))
                .unwrap();

        let addr = setup_test_server(Some(body.to_string()), StatusCode::OK).await;
        let url = format!("http://{addr}/testfile.txt");

        let filepath_clone = filepath.clone();
        let checksums_clone = checksums_path.clone();

        let mut download = task::spawn_blocking(move || {
            ensure_file_exists_or_download_http_with_config(
                &filepath_clone,
                &url,
                Some(&checksums_clone),
                5,
                Some(test_retry_config()),
                Some(0),
            )
        });

        // Non-blocking FIFO open succeeds only once `read_checksums_manifest` opens the read end
        let mut poll = tokio::time::interval(Duration::from_millis(10));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

        let mut manifest_writer = loop {
            tokio::select! {
                outcome = &mut download => {
                    panic!("downloader finished before checksum verification: {outcome:?}");
                }
                _ = poll.tick() => {
                    if let Ok(sender) = pipe::OpenOptions::new().open_sender(&checksums_path) {
                        break sender;
                    }

                    if tokio::time::Instant::now() >= deadline {
                        let outcome = release_fifo_and_join(&checksums_path, &mut download).await;
                        panic!(
                            "timed out waiting for downloader to open checksum manifest: {outcome:?}",
                        );
                    }
                }
            }
        };

        assert!(!filepath.exists());
        assert_eq!(count_partial_siblings(&filepath), 1);

        manifest_writer
            .write_all(valid_manifest.as_bytes())
            .await
            .unwrap();
        drop(manifest_writer);

        let download_result = loop {
            tokio::select! {
                outcome = &mut download => break outcome.unwrap(),
                _ = poll.tick() => {
                    // Send EOF to unblock any unexpected retry read on the FIFO
                    let _ = pipe::OpenOptions::new().open_sender(&checksums_path);

                    if tokio::time::Instant::now() >= deadline {
                        let outcome = release_fifo_and_join(&checksums_path, &mut download).await;
                        panic!(
                            "timed out waiting for downloader to complete verification: {outcome:?}",
                        );
                    }
                }
            }
        };

        download_result.unwrap();
        assert_eq!(fs::read_to_string(&filepath).unwrap(), body);
        assert_eq!(count_partial_siblings(&filepath), 0);
    }

    #[tokio::test]
    async fn test_missing_manifest_entry_download_does_not_update_manifest() {
        let temp_dir = TempDir::new().unwrap();
        let filepath = temp_dir.path().join("testfile.txt");
        let checksums_path = temp_dir.path().join("checksums.json");
        fs::write(&checksums_path, "{}").unwrap();

        let addr = setup_test_server(Some("downloaded content".to_string()), StatusCode::OK).await;
        let url = format!("http://{addr}/testfile.txt");

        let filepath_clone = filepath.clone();
        let checksums_clone = checksums_path.clone();

        let result = tokio::task::spawn_blocking(move || {
            ensure_file_exists_or_download_http_with_config(
                &filepath_clone,
                &url,
                Some(&checksums_clone),
                5,
                Some(test_retry_config()),
                Some(0),
            )
        })
        .await
        .unwrap();

        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("Checksum mismatch after retry"),
            "Unexpected error message: {err}",
        );
        assert!(!filepath.exists());
        assert_eq!(count_partial_siblings(&filepath), 0);
        assert_eq!(fs::read_to_string(&checksums_path).unwrap(), "{}");
    }

    #[rstest]
    fn test_publish_partial_cleans_up_on_rename_error() {
        let temp_dir = TempDir::new().unwrap();
        let destination = temp_dir.path().join("existing_dir");
        fs::create_dir(&destination).unwrap();
        let partial_path = partial_path_for(&destination);
        fs::write(&partial_path, b"staged bytes").unwrap();

        let err = publish_partial(&partial_path, &destination)
            .unwrap_err()
            .to_string();

        assert!(err.contains("rename "), "Unexpected error message: {err}");
        assert!(!partial_path.exists());
    }

    /// First call overstates Content-Length to fail the body read mid-stream; subsequent calls succeed.
    async fn truncated_then_full_server(good_body: &'static str) -> (SocketAddr, Arc<AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let counter = Arc::new(AtomicUsize::new(0));
        let counter_clone = counter.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        task::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let counter = counter_clone.clone();

                task::spawn(async move {
                    let mut buf = [0_u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let n = counter.fetch_add(1, Ordering::SeqCst);

                    if n == 0 {
                        let resp = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nshort";
                        let _ = sock.write_all(resp).await;
                    } else {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            good_body.len(),
                            good_body,
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                    let _ = sock.shutdown().await;
                });
            }
        });

        (addr, counter)
    }

    fn count_partial_siblings(filepath: &Path) -> usize {
        let parent = filepath.parent().unwrap();
        let stem = filepath.file_name().unwrap().to_string_lossy().into_owned();
        let prefix = format!("{stem}.partial.");
        fs::read_dir(parent)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
            .count()
    }

    #[rstest]
    #[case::operation(false, "Retryable error: Timed out after 1000ms")]
    #[case::elapsed(true, "Retryable error: Retry budget exceeded (1/1)")]
    #[tokio::test]
    async fn test_download_retry_deadline_cleans_partial(
        #[case] elapsed_budget: bool,
        #[case] expected_error: &str,
        #[values(false, true)] body_started: bool,
    ) {
        let directory = TempDir::new().unwrap();
        let filepath = directory.path().join("deadline.txt");
        let destination = filepath.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }

            if body_started {
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\na",
                    )
                    .await
                    .unwrap();
            }

            assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
        });

        let result = tokio::task::spawn_blocking(move || {
            let deadline_ms = 1_000;

            let config = RetryConfig {
                max_retries: 0,
                operation_timeout_ms: (!elapsed_budget).then_some(deadline_ms),
                max_elapsed_ms: elapsed_budget.then_some(deadline_ms),
                ..test_retry_config()
            };

            download_file(
                &destination,
                &format!("http://{addr}/deadline"),
                5,
                Some(config),
            )
            .map_err(|e| e.to_string())
        })
        .await
        .unwrap();

        tokio::time::timeout(Duration::from_secs(2), peer)
            .await
            .expect("the downloader should close the stalled connection")
            .unwrap();

        assert_eq!(result, Err(expected_error.to_string()));
        assert!(!filepath.exists());
        assert_eq!(count_partial_siblings(&filepath), 0);
    }

    #[tokio::test]
    async fn test_download_retry_budget_prevents_another_request() {
        let directory = TempDir::new().unwrap();
        let filepath = directory.path().join("budget.txt");
        let destination = filepath.clone();
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        let app = Router::new().route(
            "/budget",
            get(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                async { StatusCode::INTERNAL_SERVER_ERROR }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { serve(listener, app).await.unwrap() });

        let result = tokio::task::spawn_blocking(move || {
            // Leave time for the first TCP exchange while keeping backoff beyond the budget
            let retry_delay_ms = 2_000;

            let config = RetryConfig {
                max_retries: 2,
                initial_delay_ms: retry_delay_ms,
                max_delay_ms: retry_delay_ms,
                jitter_ms: 0,
                operation_timeout_ms: None,
                max_elapsed_ms: Some(1_000),
                ..test_retry_config()
            };

            download_file(
                &destination,
                &format!("http://{addr}/budget"),
                1,
                Some(config),
            )
            .map_err(|e| e.to_string())
        })
        .await
        .unwrap();

        server.abort();
        let _ = server.await;

        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert_eq!(
            result,
            Err("Retryable error: Retry budget exceeded (2/3)".to_string())
        );
        assert!(!filepath.exists());
        assert_eq!(count_partial_siblings(&filepath), 0);
    }

    #[tokio::test]
    async fn test_download_immediate_first_retains_later_delay() {
        let directory = TempDir::new().unwrap();
        let filepath = directory.path().join("immediate.txt");
        let destination = filepath.clone();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&requests);
        let app = Router::new().route(
            "/immediate",
            get(move || {
                let mut requests = observed.lock();
                let attempt = requests.len();
                requests.push(std::time::Instant::now());

                async move {
                    if attempt < 2 {
                        (StatusCode::INTERNAL_SERVER_ERROR, "retry")
                    } else {
                        (StatusCode::OK, "complete")
                    }
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { serve(listener, app).await.unwrap() });

        let retry_delay_ms = 100;

        let result = tokio::task::spawn_blocking(move || {
            let config = RetryConfig {
                max_retries: 2,
                initial_delay_ms: retry_delay_ms,
                max_delay_ms: retry_delay_ms,
                jitter_ms: 0,
                immediate_first: true,
                operation_timeout_ms: None,
                max_elapsed_ms: None,
                ..test_retry_config()
            };

            download_file(
                &destination,
                &format!("http://{addr}/immediate"),
                1,
                Some(config),
            )
        })
        .await
        .unwrap();

        server.abort();
        let _ = server.await;

        result.unwrap();
        let requests = requests.lock();
        assert_eq!(requests.len(), 3);
        assert!(requests[2].duration_since(requests[1]) >= Duration::from_millis(retry_delay_ms));
        assert_eq!(fs::read_to_string(&filepath).unwrap(), "complete");
        assert_eq!(count_partial_siblings(&filepath), 0);
    }

    #[rstest]
    #[case::progressing(0, 400, Ok(()), false)]
    #[case::progressing_default(0, 400, Ok(()), true)]
    #[case::stalled_headers(1200, 0, Err("Retryable error: deadline has elapsed"), false)]
    #[case::stalled_body(
        0,
        1200,
        Err("Retryable error: body stream error: deadline has elapsed"),
        false
    )]
    #[tokio::test]
    async fn download_timeout_applies_to_each_read(
        #[case] header_delay_ms: u64,
        #[case] chunk_delay_ms: u64,
        #[case] expected: Result<(), &str>,
        #[case] default_retry: bool,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let temp_dir = TempDir::new().unwrap();
        let filepath = temp_dir.path().join("streamed.txt");
        let destination = filepath.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let peer = task::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            sleep(Duration::from_millis(header_delay_ms)).await;

            if socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\na")
                .await
                .is_err()
            {
                return;
            }

            for byte in b"bcd" {
                sleep(Duration::from_millis(chunk_delay_ms)).await;

                if socket.write_all(&[*byte]).await.is_err() {
                    return;
                }
            }
        });

        let result = task::spawn_blocking(move || {
            let cfg = RetryConfig {
                max_retries: 0,
                operation_timeout_ms: None,
                max_elapsed_ms: None,
                ..test_retry_config()
            };

            let config = if default_retry { None } else { Some(cfg) };
            download_file(&destination, &format!("http://{addr}/streamed"), 1, config)
                .map_err(|e| e.to_string())
        })
        .await
        .unwrap();
        peer.await.unwrap();

        assert_eq!(
            result.as_ref().map_err(String::as_str),
            expected.as_ref().map_err(|e| *e)
        );
        assert_eq!(count_partial_siblings(&filepath), 0);
        if expected.is_ok() {
            assert_eq!(fs::read(&filepath).unwrap(), b"abcd");
        } else {
            assert!(!filepath.exists());
        }
    }

    #[tokio::test]
    async fn test_body_truncation_retries_and_recovers() {
        let temp_dir = TempDir::new().unwrap();
        let filepath = temp_dir.path().join("testfile.txt");
        let filepath_clone = filepath.clone();

        let (addr, counter) = truncated_then_full_server("complete payload").await;
        let url = format!("http://{addr}/testfile.txt");

        let result = tokio::task::spawn_blocking(move || {
            ensure_file_exists_or_download_http_with_config(
                &filepath_clone,
                &url,
                None,
                5,
                Some(test_retry_config()),
                Some(0),
            )
        })
        .await
        .unwrap();

        assert!(result.is_ok(), "should retry past the truncated response");
        assert_eq!(counter.load(Ordering::SeqCst), 2);
        assert_eq!(
            count_partial_siblings(&filepath),
            0,
            "no .partial siblings must remain after success",
        );
        let content = fs::read_to_string(&filepath).unwrap();
        assert_eq!(content, "complete payload");
    }

    #[tokio::test]
    async fn test_body_truncation_exhausts_retries_leaves_no_corrupt_file() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let temp_dir = TempDir::new().unwrap();
        let filepath = temp_dir.path().join("testfile.txt");
        let filepath_clone = filepath.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        task::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };

                task::spawn(async move {
                    let mut buf = [0_u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let resp =
                        b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nshort";
                    let _ = sock.write_all(resp).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        let url = format!("http://{addr}/testfile.txt");

        let result = tokio::task::spawn_blocking(move || {
            ensure_file_exists_or_download_http_with_config(
                &filepath_clone,
                &url,
                None,
                5,
                Some(test_retry_config()),
                Some(0),
            )
        })
        .await
        .unwrap();

        assert!(result.is_err(), "all retries should fail");
        assert!(!filepath.exists(), "no corrupt file at final path");
        assert_eq!(
            count_partial_siblings(&filepath),
            0,
            "no .partial siblings may leak after exhausted retries",
        );
    }

    #[rstest]
    fn test_partial_path_for_is_unique_and_marked() {
        let target = Path::new("/tmp/data.parquet");
        let stem = target.file_name().unwrap().to_string_lossy().into_owned();
        let expected_prefix = format!("{stem}.partial.");

        let a = partial_path_for(target);
        let b = partial_path_for(target);
        assert_ne!(a, b, "partial paths must be unique per call");
        for p in [&a, &b] {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            assert!(name.starts_with(&expected_prefix), "got {name}");
        }
    }

    #[tokio::test]
    async fn test_unrelated_partial_sibling_not_clobbered() {
        let temp_dir = TempDir::new().unwrap();
        let filepath = temp_dir.path().join("testfile.txt");
        let filepath_clone = filepath.clone();
        // A user-owned file whose name happens to start with `<target>.partial`
        let bystander = temp_dir.path().join("testfile.txt.partial");
        fs::write(&bystander, b"do not touch").unwrap();

        let server_content = "downloaded".to_string();
        let addr = setup_test_server(Some(server_content.clone()), StatusCode::OK).await;
        let url = format!("http://{addr}/testfile.txt");

        let result = tokio::task::spawn_blocking(move || {
            ensure_file_exists_or_download_http_with_config(
                &filepath_clone,
                &url,
                None,
                5,
                Some(test_retry_config()),
                Some(0),
            )
        })
        .await
        .unwrap();

        assert!(result.is_ok());
        assert_eq!(fs::read_to_string(&filepath).unwrap(), server_content);
        assert_eq!(
            fs::read_to_string(&bystander).unwrap(),
            "do not touch",
            "unrelated sibling file must be preserved",
        );
    }

    #[tokio::test]
    async fn test_download_removes_stale_partial_downloads() {
        let temp_dir = TempDir::new().unwrap();
        let filepath = temp_dir.path().join("testfile.txt");
        let filepath_clone = filepath.clone();
        let stale_partial = temp_dir.path().join("testfile.txt.partial.123.456");
        File::create(&stale_partial)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(7200))
            .unwrap();

        let server_content = "downloaded".to_string();
        let addr = setup_test_server(Some(server_content.clone()), StatusCode::OK).await;
        let url = format!("http://{addr}/testfile.txt");

        let result = tokio::task::spawn_blocking(move || {
            ensure_file_exists_or_download_http_with_config(
                &filepath_clone,
                &url,
                None,
                5,
                Some(test_retry_config()),
                Some(0),
            )
        })
        .await
        .unwrap();

        result.unwrap();
        assert_eq!(fs::read_to_string(&filepath).unwrap(), server_content);
        assert!(!stale_partial.exists());
    }

    fn calculate_sha256_bytes(data: &[u8]) -> String {
        let mut ctx = digest::Context::new(&digest::SHA256);
        ctx.update(data);
        hex::encode(ctx.finish().as_ref())
    }

    #[rstest]
    #[expect(clippy::panic_in_result_fn)]
    fn test_calculate_sha256() -> anyhow::Result<()> {
        let temp_dir = TempDir::new()?;
        let test_file_path = temp_dir.path().join("test_file.txt");
        let mut test_file = File::create(&test_file_path)?;
        let content = b"Hello, world!";
        test_file.write_all(content)?;

        let expected_hash = "315f5bdb76d078c43b8ac0064e4a0164612b1fce77c869345bfc94c75894edd3";
        let calculated_hash = calculate_sha256(&test_file_path)?;

        assert_eq!(calculated_hash, expected_hash);
        Ok(())
    }

    #[rstest]
    #[expect(clippy::panic_in_result_fn)]
    fn test_verify_sha256_checksum() -> anyhow::Result<()> {
        let temp_dir = TempDir::new()?;
        let test_file_path = temp_dir.path().join("test_file.txt");
        let mut test_file = File::create(&test_file_path)?;
        let content = b"Hello, world!";
        test_file.write_all(content)?;

        let calculated_checksum = calculate_sha256(&test_file_path)?;

        // Create checksums.json containing the checksum
        let checksums_path = temp_dir.path().join("checksums.json");
        let checksums_data = json!({
            "test_file.txt": format!("sha256:{}", calculated_checksum)
        });
        let checksums_file = File::create(&checksums_path)?;
        let writer = BufWriter::new(checksums_file);
        to_writer(writer, &checksums_data)?;

        let is_valid = verify_sha256_checksum(&test_file_path, &checksums_path)?;
        assert!(is_valid, "The checksum should be valid");
        Ok(())
    }

    #[rstest]
    fn test_verify_sha256_checksum_rejects_non_string_entry() {
        let temp_dir = TempDir::new().unwrap();
        let test_file_path = temp_dir.path().join("test_file.txt");
        fs::write(&test_file_path, b"Hello, world!").unwrap();
        let checksums_path = temp_dir.path().join("checksums.json");
        fs::write(&checksums_path, r#"{"test_file.txt": 5}"#).unwrap();

        let error = verify_sha256_checksum(&test_file_path, &checksums_path).unwrap_err();

        assert_eq!(
            error.to_string(),
            format!(
                "checksum for test_file.txt in {} is not a string",
                checksums_path.display()
            )
        );
    }

    #[rstest]
    fn test_verify_sha256_checksum_rejects_non_object_manifest() {
        let temp_dir = TempDir::new().unwrap();
        let test_file_path = temp_dir.path().join("test_file.txt");
        fs::write(&test_file_path, b"Hello, world!").unwrap();
        let checksums_path = temp_dir.path().join("checksums.json");
        fs::write(&checksums_path, "[]").unwrap();

        let error = verify_sha256_checksum(&test_file_path, &checksums_path).unwrap_err();

        assert_eq!(
            error.to_string(),
            format!(
                "checksums file {} is not a JSON object",
                checksums_path.display()
            )
        );
    }

    #[cfg(unix)]
    #[rstest]
    fn test_verify_sha256_checksum_rejects_non_utf8_file_name() {
        use std::os::unix::ffi::OsStrExt;

        let temp_dir = TempDir::new().unwrap();
        let test_file_path = temp_dir
            .path()
            .join(std::ffi::OsStr::from_bytes(b"bad\xff.txt"));
        let checksums_path = temp_dir.path().join("checksums.json");
        fs::write(&checksums_path, "{}").unwrap();

        let error = verify_sha256_checksum(&test_file_path, &checksums_path).unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("no UTF-8 file name in {}", test_file_path.display())
        );
    }

    #[rstest]
    fn test_update_sha256_checksums_replaces_manifest_without_leftovers() {
        let temp_dir = TempDir::new().unwrap();
        let checksums_path = temp_dir.path().join("checksums.json");
        fs::write(&checksums_path, r#"{"existing.txt": "sha256:aaa"}"#).unwrap();

        update_sha256_checksums(&temp_dir.path().join("new.txt"), &checksums_path, "bbb").unwrap();

        let manifest: Value =
            serde_json::from_str(&fs::read_to_string(&checksums_path).unwrap()).unwrap();
        assert_eq!(
            manifest,
            json!({"existing.txt": "sha256:aaa", "new.txt": "sha256:bbb"})
        );
        let entries: Vec<_> = fs::read_dir(temp_dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![OsString::from("checksums.json")]);
    }

    #[rstest]
    fn test_update_sha256_checksums_rejects_non_object_manifest() {
        let temp_dir = TempDir::new().unwrap();
        let checksums_path = temp_dir.path().join("checksums.json");
        fs::write(&checksums_path, "[]").unwrap();

        let error =
            update_sha256_checksums(&temp_dir.path().join("new.txt"), &checksums_path, "bbb")
                .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!(
                "checksums file {} is not a JSON object",
                checksums_path.display()
            )
        );
        assert_eq!(fs::read_to_string(&checksums_path).unwrap(), "[]");
    }

    #[rstest]
    fn test_remove_stale_partials_only_removes_old_download_partials() {
        let temp_dir = TempDir::new().unwrap();
        let filepath = temp_dir.path().join("testfile.txt");
        let two_hours_ago = std::time::SystemTime::now() - Duration::from_secs(7200);

        let write_file = |name: &str, stale: bool| {
            let path = temp_dir.path().join(name);
            let file = File::create(&path).unwrap();

            if stale {
                file.set_modified(two_hours_ago).unwrap();
            }

            path
        };

        let stale_partial = write_file("testfile.txt.partial.123.456", true);
        let fresh_partial = write_file("testfile.txt.partial.124.457", false);
        let bystander = write_file("testfile.txt.partial", true);
        let non_numeric = write_file("testfile.txt.partial.abc.def", true);
        let other_target = write_file("other.txt.partial.123.456", true);

        remove_stale_partials(&filepath);

        assert!(!stale_partial.exists());
        assert!(fresh_partial.exists());
        assert!(bystander.exists());
        assert!(non_numeric.exists());
        assert!(other_target.exists());
    }
}
