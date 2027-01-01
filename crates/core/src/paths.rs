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

//! Utility functions for resolving project and workspace directory paths.

use std::path::{Path, PathBuf};

/// Returns the workspace root directory path.
///
/// This is the directory containing the top-level `Cargo.toml` with the
/// `[workspace]` section, typically where `python/` and `docs/` are located.
///
/// The path resolves only in processes that Cargo starts for a package inside the workspace, such as
/// `cargo run` and `cargo test`. Projects that depend on this crate cannot use it to locate the
/// NautilusTrader source.
///
/// # Panics
///
/// Panics if the `CARGO_MANIFEST_DIR` environment variable is not set at run time or
/// none of its ancestors contains `python/pyproject.toml`.
#[must_use]
pub fn get_workspace_root_path() -> PathBuf {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set");
    Path::new(&manifest_dir)
        .ancestors()
        .find(|dir| dir.join("python/pyproject.toml").is_file())
        .expect("Failed to get workspace root")
        .to_path_buf()
}

/// Returns the project root directory path.
///
/// For this monorepo, the project root is the same as the workspace root.
///
/// # Panics
///
/// Panics if the workspace root path cannot be determined.
#[must_use]
pub fn get_project_root_path() -> PathBuf {
    get_workspace_root_path()
}

/// Returns the test data directory path.
///
/// When `TEST_DATA_ROOT_PATH` is set, this is the `test_data` directory under that path. A relative
/// value resolves against the workspace root. An absolute value works in any process, including one
/// started outside Cargo or from another project.
///
/// # Panics
///
/// Panics if the workspace root is needed and cannot be determined.
#[must_use]
pub fn get_test_data_path() -> PathBuf {
    match std::env::var_os("TEST_DATA_ROOT_PATH").map(PathBuf::from) {
        Some(root) if root.is_absolute() => root.join("test_data"),
        Some(root) => get_project_root_path().join(root).join("test_data"),
        None => get_project_root_path().join("test_data"),
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn test_workspace_root_contains_python_pyproject() {
        let root = get_workspace_root_path();
        assert!(
            root.join("python/pyproject.toml").is_file(),
            "Workspace root should contain python/pyproject.toml, was: {root:?}"
        );
    }

    #[rstest]
    fn test_workspace_root_contains_crates_dir() {
        let root = get_workspace_root_path();
        assert!(
            root.join("crates").is_dir(),
            "Workspace root should contain crates/ directory, was: {root:?}"
        );
    }

    #[rstest]
    fn test_project_root_equals_workspace_root() {
        assert_eq!(get_project_root_path(), get_workspace_root_path());
    }

    #[rstest]
    fn test_test_data_path_contains_checksum_manifest() {
        let test_data = get_test_data_path();
        assert!(
            test_data.join("large/checksums.json").is_file(),
            "Test data should contain the large-file checksum manifest, path: {test_data:?}"
        );
    }
}
