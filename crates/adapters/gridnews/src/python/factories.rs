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

//! Python bindings for `GridNews` live node registration.

use nautilus_common::factories::DataClientFactory;
use pyo3::prelude::*;

use crate::factories::GridNewsDataClientFactory;

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl GridNewsDataClientFactory {
    /// Registers a `GridNewsDataClient` with a live node.
    #[new]
    const fn py_new() -> Self {
        Self
    }

    #[pyo3(name = "name")]
    fn py_name(&self) -> &str {
        self.name()
    }
}
