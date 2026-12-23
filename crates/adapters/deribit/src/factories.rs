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

//! Factory functions for creating Deribit clients and components.

use std::{any::Any, cell::RefCell, rc::Rc};

use nautilus_common::{
    cache::CacheView,
    clients::{DataClient, ExecutionClient},
    clock::Clock,
    factories::{ClientConfig, DataClientFactory, ExecutionClientFactory},
    live::runner::try_get_exec_event_sender,
};
use nautilus_live::ExecutionClientCore;
use nautilus_model::{
    enums::{AccountType, OmsType},
    identifiers::{ClientId, TraderId},
};

use crate::{
    common::consts::{DERIBIT, DERIBIT_VENUE},
    config::{DeribitDataClientConfig, DeribitExecutionClientConfig},
    data::DeribitDataClient,
    execution::DeribitExecutionClient,
};

impl ClientConfig for DeribitDataClientConfig {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Factory for creating Deribit data clients.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.deribit", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.deribit")
)]
pub struct DeribitDataClientFactory;

impl DeribitDataClientFactory {
    /// Creates a new [`DeribitDataClientFactory`] instance.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Default for DeribitDataClientFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl DataClientFactory for DeribitDataClientFactory {
    fn create(
        &self,
        name: &str,
        config: &dyn ClientConfig,
        _cache: CacheView,
        _clock: Rc<RefCell<dyn Clock>>,
    ) -> anyhow::Result<Box<dyn DataClient>> {
        let deribit_config = config
            .as_any()
            .downcast_ref::<DeribitDataClientConfig>()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Invalid config type for DeribitDataClientFactory. Expected DeribitDataClientConfig, was {config:?}",
                )
            })?
            .clone();

        let client_id = ClientId::from(name);
        let client = DeribitDataClient::new(client_id, deribit_config)?;
        Ok(Box::new(client))
    }

    fn name(&self) -> &'static str {
        DERIBIT
    }

    fn config_type(&self) -> &'static str {
        "DeribitDataClientConfig"
    }
}

impl ClientConfig for DeribitExecutionClientConfig {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Factory for creating Deribit execution clients.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.deribit", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.deribit")
)]
pub struct DeribitExecutionClientFactory;

impl DeribitExecutionClientFactory {
    /// Creates a new [`DeribitExecutionClientFactory`] instance.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Default for DeribitExecutionClientFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecutionClientFactory for DeribitExecutionClientFactory {
    fn create(
        &self,
        trader_id: TraderId,
        name: &str,
        config: &dyn ClientConfig,
        cache: CacheView,
        _clock: Rc<RefCell<dyn Clock>>,
    ) -> anyhow::Result<Box<dyn ExecutionClient>> {
        let deribit_config = config
            .as_any()
            .downcast_ref::<DeribitExecutionClientConfig>()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Invalid config type for DeribitExecutionClientFactory. Expected DeribitExecutionClientConfig, was {config:?}",
                )
            })?
            .clone();

        // Deribit uses netting (derivatives only, no hedging)
        let oms_type = OmsType::Netting;
        let account_type = AccountType::Margin;

        let client_id = ClientId::from(name);

        let core = ExecutionClientCore::new(
            trader_id,
            client_id,
            *DERIBIT_VENUE,
            oms_type,
            deribit_config.account_id,
            account_type,
            None, // base_currency
            cache,
        );

        let mut client = DeribitExecutionClient::new(core, deribit_config)?;
        if let Some(sender) = try_get_exec_event_sender() {
            client.set_event_sender(sender);
        }

        Ok(Box::new(client))
    }

    fn name(&self) -> &'static str {
        DERIBIT
    }

    fn config_type(&self) -> &'static str {
        "DeribitExecutionClientConfig"
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use nautilus_common::{
        cache::Cache,
        clock::VirtualClock,
        factories::{ClientConfig, DataClientFactory},
        live::runner::{replace_exec_event_sender, set_data_event_sender},
        messages::{DataEvent, ExecutionEvent},
    };
    use nautilus_core::UnixNanos;
    use rstest::rstest;

    use super::*;
    use crate::http::models::DeribitProductType;

    fn setup_test_env() {
        // Initialize data event sender for tests
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
        set_data_event_sender(sender);
    }

    #[rstest]
    fn test_deribit_data_client_factory_creation() {
        let factory = DeribitDataClientFactory::new();
        assert_eq!(factory.name(), DERIBIT);
        assert_eq!(factory.config_type(), "DeribitDataClientConfig");
    }

    #[rstest]
    fn test_deribit_data_client_factory_default() {
        let factory = DeribitDataClientFactory::new();
        assert_eq!(factory.name(), DERIBIT);
    }

    #[rstest]
    fn test_deribit_data_client_config_implements_client_config() {
        let config = DeribitDataClientConfig {
            product_types: vec![DeribitProductType::Future],
            ..Default::default()
        };

        let boxed_config: Box<dyn ClientConfig> = Box::new(config);
        let downcasted = boxed_config
            .as_any()
            .downcast_ref::<DeribitDataClientConfig>();

        assert!(downcasted.is_some());
    }

    #[rstest]
    fn test_deribit_data_client_factory_creates_client() {
        setup_test_env();

        let factory = DeribitDataClientFactory::new();

        let config = DeribitDataClientConfig {
            product_types: vec![DeribitProductType::Future],
            environment: crate::common::enums::DeribitEnvironment::Testnet,
            ..Default::default()
        };

        let cache = Rc::new(RefCell::new(Cache::default()));
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let result = factory.create("DERIBIT-TEST", &config, cache.into(), clock);
        assert!(result.is_ok());

        let client = result.unwrap();
        assert_eq!(client.client_id(), ClientId::from("DERIBIT-TEST"));
    }

    #[rstest]
    fn test_execution_factory_installs_sender_and_start_rebinds_it() {
        let (factory_sender, mut factory_receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_exec_event_sender(factory_sender);
        let factory = DeribitExecutionClientFactory::new();
        let config = DeribitExecutionClientConfig::default();
        let cache = Rc::new(RefCell::new(Cache::default()));
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let mut client = factory
            .create(
                TraderId::from("TESTER-001"),
                "DERIBIT",
                &config,
                cache.into(),
                clock,
            )
            .unwrap();

        let before_start = UnixNanos::from(11);
        client
            .generate_account_state(vec![], vec![], true, before_start, None)
            .unwrap();

        let (start_sender, mut start_receiver) = tokio::sync::mpsc::unbounded_channel();
        replace_exec_event_sender(start_sender);
        client.start().unwrap();
        let after_start = UnixNanos::from(22);
        client
            .generate_account_state(vec![], vec![], true, after_start, None)
            .unwrap();

        for (event, timestamp) in [
            (factory_receiver.try_recv(), before_start),
            (start_receiver.try_recv(), after_start),
        ] {
            let ExecutionEvent::Account(state) = event.unwrap() else {
                panic!("expected an account event");
            };

            assert_eq!(state.account_id, config.account_id);
            assert_eq!(state.ts_event, timestamp);
        }

        assert!(factory_receiver.try_recv().is_err());
        assert!(start_receiver.try_recv().is_err());
    }
}
