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

#![warn(clippy::clone_on_ref_ptr)]

mod test_cache_database_postgres;
mod test_cache_postgres;
mod test_cache_redis;
mod test_redis_queries;

#[cfg(all(feature = "defi", any(feature = "redis", feature = "postgres")))]
mod defi_currency;

#[cfg(all(target_os = "linux", any(feature = "redis", feature = "postgres")))]
mod order_list_restart;

#[cfg(all(target_os = "linux", any(feature = "redis", feature = "postgres")))]
mod position_archive_restart;

#[cfg(all(target_os = "linux", any(feature = "redis", feature = "postgres")))]
mod position_flip;

#[cfg(all(target_os = "linux", any(feature = "redis", feature = "postgres")))]
mod position_reopen;
