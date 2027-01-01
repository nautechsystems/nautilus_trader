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

//! Order book settings shared by the live testers.

use std::num::NonZeroUsize;

use nautilus_common::config::{ConfigError, ConfigResult};

/// Resolves the configured book interval, which must be positive.
pub(super) fn resolve_book_interval(book_interval_ms: usize) -> ConfigResult<NonZeroUsize> {
    NonZeroUsize::new(book_interval_ms)
        .ok_or_else(|| ConfigError::range("book_interval_ms", "must be positive, was 0"))
}

/// Resolves the configured book depth, which must be positive when set.
pub(super) fn resolve_book_depth(book_depth: Option<usize>) -> ConfigResult<Option<NonZeroUsize>> {
    book_depth
        .map(|depth| {
            NonZeroUsize::new(depth)
                .ok_or_else(|| ConfigError::range("book_depth", "must be positive, was 0"))
        })
        .transpose()
}
