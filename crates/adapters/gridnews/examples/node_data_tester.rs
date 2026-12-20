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

//! Requests recent news and listens for live news for one symbol.
//!
//! Set `GRIDNEWS_API_KEY` to a key with Query API and Stream API access.
//! Pass a provider symbol as the first argument or use the default, NVDA.

use std::{any::Any, num::NonZeroUsize, time::Duration};

use anyhow::Context;
use nautilus_common::{
    actor::{DataActor, DataActorConfig, DataActorCore},
    enums::Environment,
    factories::DataClientFactory,
    messages::data::DataResponseEnvelope,
    nautilus_actor,
};
use nautilus_core::Params;
use nautilus_gridnews::{
    config::GridNewsDataClientConfig, factories::GridNewsDataClientFactory, news::GridNewsEvent,
};
use nautilus_live::node::LiveNode;
use nautilus_model::{
    data::{CustomData, CustomDataTrait, DataType},
    identifiers::{ClientId, TraderId},
};
use serde_json::json;

const RUN_DURATION: Duration = Duration::from_secs(300);
const SEARCH_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);
const SEARCH_LIMIT: NonZeroUsize = NonZeroUsize::new(5).expect("positive search limit");

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let symbol = std::env::args().nth(1).unwrap_or_else(|| "NVDA".into());
    let symbol = symbol.trim().to_ascii_uppercase();
    anyhow::ensure!(
        !symbol.is_empty() && !symbol.contains(',') && !symbol.chars().any(char::is_whitespace),
        "Specify one GridNews symbol"
    );

    let factory = GridNewsDataClientFactory;
    let client_id = ClientId::from(factory.name());
    let mut node = LiveNode::builder(TraderId::from("TESTER-001"), Environment::Live)?
        .with_name("GRIDNEWS-DATA-TESTER")
        .with_load_state(false)
        .with_save_state(false)
        .with_reconciliation(false)
        .with_timeout_portfolio_secs(0)
        .with_delay_post_stop_secs(2)
        .add_data_client(
            None,
            Box::new(factory),
            Box::new(GridNewsDataClientConfig::default()),
        )?
        .build()?;

    let data_type = DataType::new(GridNewsEvent::type_name_static(), None, None);
    node.add_actor(GridNewsDataTester {
        core: DataActorCore::new(DataActorConfig::default()),
        client_id,
        data_type,
        symbol,
    })?;

    let handle = node.handle();
    let run = node.run();
    tokio::pin!(run);

    tokio::select! {
        result = &mut run => result?,
        () = tokio::time::sleep(RUN_DURATION) => {
            handle.stop();
            run.await?;
        }
    }

    Ok(())
}

#[derive(Debug)]
struct GridNewsDataTester {
    core: DataActorCore,
    client_id: ClientId,
    data_type: DataType,
    symbol: String,
}

nautilus_actor!(GridNewsDataTester);

impl DataActor for GridNewsDataTester {
    fn on_start(&mut self) -> anyhow::Result<()> {
        let end = self.clock().utc_now();
        let start = end.checked_sub(SEARCH_WINDOW)?;

        let params = Params::new(
            [
                ("symbols".into(), json!(self.symbol)),
                ("skip_catalog_data".into(), json!(true)),
            ]
            .into(),
        );

        let request_id = self.request_data(
            self.data_type.clone(),
            self.client_id,
            Some(start),
            Some(end),
            Some(SEARCH_LIMIT),
            Some(params),
        )?;
        log::info!(
            "Requested GridNews history for {}, request {request_id}",
            self.symbol
        );

        let params = Params::new([("symbol".into(), json!(self.symbol))].into());
        self.subscribe_data(self.data_type.clone(), Some(self.client_id), Some(params));

        Ok(())
    }

    fn on_stop(&mut self) -> anyhow::Result<()> {
        self.unsubscribe_data(self.data_type.clone(), Some(self.client_id), None);
        Ok(())
    }

    fn on_data(&mut self, data: &CustomData) -> anyhow::Result<()> {
        log_item("Live", data)
    }

    fn on_historical_data(&mut self, data: &dyn Any) -> anyhow::Result<()> {
        let items = data
            .downcast_ref::<Vec<CustomData>>()
            .context("expected a GridNews history batch")?;
        log::info!("Received {} GridNews history items", items.len());

        for data in items {
            log_item("Historical", data)?;
        }

        Ok(())
    }

    fn on_data_response(&mut self, response: &DataResponseEnvelope) -> anyhow::Result<()> {
        if let Some(reason) = response.failure_reason() {
            log::error!(
                "GridNews history request {} failed, {reason}",
                response.correlation_id()
            );
        }

        Ok(())
    }
}

fn log_item(origin: &str, data: &CustomData) -> anyhow::Result<()> {
    let item = data
        .data
        .as_any()
        .downcast_ref::<GridNewsEvent>()
        .context("expected GridNewsEvent")?;
    log::info!(
        "{origin} GridNews {:?} {}, symbols {:?}, event time {}, observed at {}",
        item.kind,
        item.id,
        item.symbols,
        item.ts_event,
        item.ts_init,
    );

    Ok(())
}
