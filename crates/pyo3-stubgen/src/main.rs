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

use std::{env, io, path::PathBuf};

// Link the bindings so their inventory submissions are available to the renderer
use nautilus_pyo3 as _;
use nautilus_pyo3_stubgen::StubInfo;

fn main() -> anyhow::Result<()> {
    let mut stub_info = stub_info()?;
    if let Some(output) = env::args_os().nth(1) {
        stub_info.python_root = PathBuf::from(output);
    }

    stub_info.generate()
}

fn stub_info() -> anyhow::Result<StubInfo> {
    let current_dir = env::current_dir()?;

    let pyproject_path = current_dir
        .ancestors()
        .map(|path| path.join("python").join("pyproject.toml"))
        .find(|path| path.is_file())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "Cannot find python/pyproject.toml from {}",
                    current_dir.display()
                ),
            )
        })?;

    StubInfo::from_pyproject_toml(pyproject_path)
}
