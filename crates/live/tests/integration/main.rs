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

mod account;
#[path = "../common/dispatch.rs"]
mod dispatch_fixtures;
mod execution;
mod external_account;
#[path = "../common/external_msgbus.rs"]
mod external_msgbus_fixtures;
mod node;
#[path = "../common/startup.rs"]
mod startup;
mod stress;

#[cfg(feature = "streaming")]
mod streaming;

#[cfg(all(feature = "simulation", madsim))]
mod testers;
