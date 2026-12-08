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

//! Render Python stubs from the linked bindings' metadata.
//!
//! [`StubInfo`] gathers inventory records from `pyo3-stub-gen` and groups them by Python module.
//! Each [`generate::Module`] renders one stub file. The definition types implement
//! [`std::fmt::Display`] to render individual classes, methods, and other declarations.

#[allow(
    clippy::default_trait_access,
    clippy::doc_markdown,
    clippy::equatable_if_let,
    clippy::explicit_iter_loop,
    clippy::implicit_clone,
    clippy::items_after_statements,
    clippy::let_and_return,
    clippy::map_unwrap_or,
    clippy::needless_pass_by_value,
    clippy::needless_raw_string_hashes,
    clippy::redundant_clone,
    clippy::single_char_pattern,
    clippy::uninlined_format_args,
    clippy::unnecessary_debug_formatting,
    clippy::use_self,
    reason = "Preserve the imported renderer source style"
)]
pub mod generate;
#[allow(
    clippy::collapsible_if,
    clippy::doc_markdown,
    clippy::use_self,
    reason = "Preserve the imported renderer source style"
)]
pub mod pyproject;
pub mod rule_name;

pub use generate::StubInfo;
use pyo3_stub_gen::{TypeInfo, type_info};
