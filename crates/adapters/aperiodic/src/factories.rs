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

//! Live node factory for Aperiodic.
//!
//! Register [`AperiodicDataClientFactory`] with an [`AperiodicDataClientConfig`]. Its default
//! client name is `APERIODIC`. Use the registered name to address requests and subscriptions.

use std::{any::Any, cell::RefCell, rc::Rc};

use nautilus_common::{
    cache::CacheView,
    clients::DataClient,
    clock::Clock,
    factories::{ClientConfig, DataClientFactory},
    live::try_get_data_event_sender,
};
use nautilus_model::identifiers::ClientId;

use crate::{config::AperiodicDataClientConfig, data::AperiodicDataClient};

/// Factory for creating Aperiodic data clients.
#[derive(Clone, Copy, Debug, Default)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.aperiodic", frozen, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.aperiodic")
)]
pub struct AperiodicDataClientFactory;

impl DataClientFactory for AperiodicDataClientFactory {
    fn create(
        &self,
        name: &str,
        config: &dyn ClientConfig,
        _cache: CacheView,
        _clock: Rc<RefCell<dyn Clock>>,
    ) -> anyhow::Result<Box<dyn DataClient>> {
        let config = config
            .as_any()
            .downcast_ref::<AperiodicDataClientConfig>()
            .ok_or_else(|| anyhow::anyhow!("Aperiodic requires AperiodicDataClientConfig"))?;
        let sender = try_get_data_event_sender()
            .ok_or_else(|| anyhow::anyhow!("Aperiodic data event sender is not initialized"))?;
        let client = AperiodicDataClient::new(ClientId::from(name), config.clone(), sender)?;
        Ok(Box::new(client))
    }

    fn name(&self) -> &'static str {
        "APERIODIC"
    }

    fn config_type(&self) -> &'static str {
        "AperiodicDataClientConfig"
    }
}

impl ClientConfig for AperiodicDataClientConfig {
    fn as_any(&self) -> &dyn Any {
        self
    }
}
