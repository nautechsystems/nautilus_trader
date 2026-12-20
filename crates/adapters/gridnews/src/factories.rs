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

//! Live node registration for [GridNews](https://www.gridnews.io/docs/introduction?ref=nautilus).

use std::{any::Any, cell::RefCell, rc::Rc};

use nautilus_common::{
    cache::CacheView,
    clients::DataClient,
    clock::Clock,
    factories::{ClientConfig, DataClientFactory},
    live::try_get_data_event_sender,
};
use nautilus_model::identifiers::ClientId;

use crate::{config::GridNewsDataClientConfig, data::GridNewsDataClient};

/// Registers a [`GridNewsDataClient`] with a live node.
#[derive(Clone, Copy, Debug, Default)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.gridnews", frozen, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.gridnews")
)]
pub struct GridNewsDataClientFactory;

impl DataClientFactory for GridNewsDataClientFactory {
    fn create(
        &self,
        name: &str,
        config: &dyn ClientConfig,
        _cache: CacheView,
        _clock: Rc<RefCell<dyn Clock>>,
    ) -> anyhow::Result<Box<dyn DataClient>> {
        let config = config
            .as_any()
            .downcast_ref::<GridNewsDataClientConfig>()
            .ok_or_else(|| anyhow::anyhow!("GridNews requires GridNewsDataClientConfig"))?;
        let sender = try_get_data_event_sender()
            .ok_or_else(|| anyhow::anyhow!("GridNews data event sender is not initialized"))?;
        let client = GridNewsDataClient::new(ClientId::from(name), config, sender)?;
        Ok(Box::new(client))
    }

    fn name(&self) -> &'static str {
        "GRIDNEWS"
    }

    fn config_type(&self) -> &'static str {
        "GridNewsDataClientConfig"
    }
}

impl ClientConfig for GridNewsDataClientConfig {
    fn as_any(&self) -> &dyn Any {
        self
    }
}
