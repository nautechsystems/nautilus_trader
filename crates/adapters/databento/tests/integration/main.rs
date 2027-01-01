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

#[allow(
    dead_code,
    reason = "some test fixtures are only used under the live feature"
)]
#[path = "../common/mod.rs"]
mod common;

mod historical;
mod loader;
mod mbo_promotion;
mod python;
mod settlement;

#[cfg(feature = "live")]
mod batches;
#[cfg(feature = "live")]
mod data_client;
#[cfg(feature = "live")]
mod feed_handler;
#[cfg(feature = "live")]
mod live_client;
