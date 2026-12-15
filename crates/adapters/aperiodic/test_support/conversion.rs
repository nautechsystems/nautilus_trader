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

// Compiled in the benchmark and fuzz binaries to keep the decoding APIs private
#[allow(
    dead_code,
    unreachable_pub,
    unused_imports,
    reason = "standalone conversion harnesses exercise subsets of these modules"
)]
#[path = "../src/common/mod.rs"]
mod common;
#[allow(
    dead_code,
    unreachable_pub,
    unused_imports,
    reason = "history types share a module with the public loader"
)]
#[path = "../src/config.rs"]
mod config;
#[allow(
    dead_code,
    unreachable_pub,
    unused_imports,
    reason = "history types share a module with the public loader"
)]
#[path = "../src/http/mod.rs"]
mod http;
#[allow(
    dead_code,
    unreachable_pub,
    unused_imports,
    reason = "history types share a module with the public loader"
)]
#[path = "../src/loaders.rs"]
mod loaders;
#[allow(
    dead_code,
    unreachable_pub,
    unused_imports,
    reason = "standalone conversion harnesses exercise subsets of these modules"
)]
#[path = "../src/websocket/messages.rs"]
mod messages;
#[allow(
    dead_code,
    unreachable_pub,
    unused_imports,
    reason = "standalone conversion harnesses exercise subsets of these modules"
)]
#[path = "../src/parquet.rs"]
mod parquet;
