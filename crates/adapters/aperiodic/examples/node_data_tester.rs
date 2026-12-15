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

//! Streams 1-minute arrival-clock aggregates from three venues for up to 150 seconds.
//!
//! Set `APERIODIC_API_KEY` to a key with access to the live channels. The node also needs
//! access to Binance USD-M public instrument metadata.

use std::time::Duration;

use nautilus_aperiodic::{
    config::AperiodicDataClientConfig,
    data_types::AperiodicDataset,
    factories::AperiodicDataClientFactory,
    instruments::AperiodicInstrument,
    series::{AperiodicClock, AperiodicInterval, AperiodicSeries},
};
use nautilus_common::{
    actor::{DataActor, DataActorConfig, DataActorCore},
    enums::Environment,
    factories::DataClientFactory,
    nautilus_actor,
};
use nautilus_core::{Params, datetime::nanos_to_millis, time::get_atomic_clock_realtime};
use nautilus_live::node::LiveNode;
use nautilus_model::{
    data::{CustomData, DataType},
    identifiers::{ClientId, TraderId},
};
use serde_json::json;

const MINUTE_MS: u64 = 60_000;
const RUN_SECONDS: u64 = 150;
const DATASETS: [AperiodicDataset; 2] = [AperiodicDataset::Ohlcv, AperiodicDataset::Flow];

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let factory = AperiodicDataClientFactory;
    let client_id = ClientId::from(factory.name());
    let instrument = AperiodicInstrument::BinanceBtcUsdt;
    let mut node = LiveNode::builder(TraderId::from("TESTER-001"), Environment::Live)?
        .with_name("APERIODIC-DATA-TESTER")
        .with_load_state(false)
        .with_save_state(false)
        .with_reconciliation(false)
        .with_timeout_portfolio_secs(0)
        .with_delay_post_stop_secs(0)
        .add_data_client(
            None,
            Box::new(factory),
            Box::new(AperiodicDataClientConfig::default()),
        )?
        .build()?;

    let mut data_types: Vec<_> = DATASETS
        .iter()
        .map(|dataset| dataset.data_type(instrument))
        .collect();

    for (dataset, exchange, symbol) in [
        (
            AperiodicDataset::Ohlcv,
            "okx-perps",
            "perpetual-BTC-USDT:USDT",
        ),
        (
            AperiodicDataset::Vtwap,
            "hyperliquid-perps",
            "perpetual-XYZ:TSLA-USDC:USDC",
        ),
    ] {
        let series = AperiodicSeries::new(
            dataset,
            exchange,
            symbol,
            AperiodicInterval::Minute1,
            AperiodicClock::Arrival,
        )?;

        data_types.push(series.data_type());
    }

    node.add_actor(AperiodicDataTester {
        core: DataActorCore::new(DataActorConfig::default()),
        client_id,
        data_types,
    })?;

    let handle = node.handle();
    let run = node.run();
    tokio::pin!(run);

    tokio::select! {
        result = &mut run => result?,
        () = tokio::time::sleep(Duration::from_secs(RUN_SECONDS)) => {
            handle.stop();
            run.await?;
        }
    }

    Ok(())
}

#[derive(Debug)]
struct AperiodicDataTester {
    core: DataActorCore,
    client_id: ClientId,
    data_types: Vec<DataType>,
}

nautilus_actor!(AperiodicDataTester);

impl DataActor for AperiodicDataTester {
    fn on_start(&mut self) -> anyhow::Result<()> {
        let now_ms = nanos_to_millis(get_atomic_clock_realtime().get_time_ns().as_u64());
        let since = (now_ms / MINUTE_MS - 5) * MINUTE_MS;

        let params = Params::new(
            [
                ("since".into(), json!(since)),
                ("snapshot".into(), json!(true)),
            ]
            .into(),
        );

        for data_type in self.data_types.clone() {
            self.subscribe_data(data_type, Some(self.client_id), Some(params.clone()));
        }

        Ok(())
    }

    fn on_stop(&mut self) -> anyhow::Result<()> {
        for data_type in self.data_types.clone() {
            self.unsubscribe_data(data_type, Some(self.client_id), None);
        }

        Ok(())
    }

    fn on_data(&mut self, data: &CustomData) -> anyhow::Result<()> {
        log::info!("{:?}", data.data);
        Ok(())
    }
}
