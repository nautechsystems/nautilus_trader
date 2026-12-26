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

//! Example smoke-test for Lighter Core binary options market data.
//!
//! Requests the open markets that match the constants below, then streams quotes, trades, books,
//! trading status, and final closes for those that expire first. No orders are placed and no
//! credentials are required.
//!
//! The defaults select Verdict markets on Lighter Testnet. To stream the native ETH Up/Down series,
//! set `LIGHTER_ENVIRONMENT` to `LighterEnvironment::Mainnet`, `CREATOR_ACCOUNT_INDEX` to `None`, and
//! `TAG` to `Some("eth-updown-5m")`. Restart the tester to select later windows.
//!
//! Run with: `cargo run --example lighter-binary-options-data-tester --package nautilus-lighter --features examples`

use log::LevelFilter;
use nautilus_common::{enums::Environment, logging::logger::LoggerConfig};
use nautilus_core::time::get_atomic_clock_realtime;
use nautilus_lighter::{
    common::{consts::LIGHTER, enums::LighterEnvironment},
    config::{LighterBinaryOptionsConfig, LighterDataClientConfig},
    factories::LighterDataClientFactory,
    http::client::LighterHttpClient,
};
use nautilus_live::node::LiveNode;
use nautilus_model::{
    identifiers::{ClientId, InstrumentId, TraderId},
    instruments::Instrument,
};
use nautilus_testkit::testers::{DataTester, DataTesterConfig};

const LIGHTER_ENVIRONMENT: LighterEnvironment = LighterEnvironment::Testnet;
const CREATOR_ACCOUNT_INDEX: Option<u64> = Some(11); // Verdict on Lighter Testnet
const TAG: Option<&str> = None;
const MAX_MARKETS: usize = 3;
const TRADER_ID: &str = "TESTER-001";
const NODE_NAME: &str = "LIGHTER-BINARY-OPTIONS-DATA-TESTER-001";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    dotenvy::dotenv().ok();

    let environment = Environment::Live;
    let trader_id = TraderId::from(TRADER_ID);
    let node_name = NODE_NAME.to_string();
    let client_id = ClientId::new(LIGHTER);

    let binary_options = LighterBinaryOptionsConfig::builder()
        .maybe_creator_account_index(CREATOR_ACCOUNT_INDEX)
        .maybe_tag(TAG.map(str::to_string))
        .build();
    let instrument_ids = request_open_instrument_ids(&binary_options).await?;

    let lighter_config = LighterDataClientConfig::builder()
        .environment(LIGHTER_ENVIRONMENT)
        .binary_options(binary_options)
        .build();

    let client_factory = LighterDataClientFactory::new();

    let log_config = LoggerConfig {
        stdout_level: LevelFilter::Info,
        ..Default::default()
    };

    let mut node = LiveNode::builder(trader_id, environment)?
        .with_name(node_name)
        .with_logging(log_config)
        .with_delay_post_stop_secs(2)
        .add_data_client(
            Some(LIGHTER.to_string()),
            Box::new(client_factory),
            Box::new(lighter_config),
        )?
        .build()?;

    let tester_config = DataTesterConfig::builder()
        .client_id(client_id)
        .instrument_ids(instrument_ids)
        .subscribe_book_deltas(true)
        .subscribe_quotes(true)
        .subscribe_trades(true)
        .subscribe_instrument_status(true)
        .subscribe_instrument_close(true)
        .request_trades(true)
        .manage_book(true)
        .build()?;

    let tester = DataTester::new(tester_config);

    node.add_actor(tester)?;
    node.run().await?;

    Ok(())
}

async fn request_open_instrument_ids(
    config: &LighterBinaryOptionsConfig,
) -> anyhow::Result<Vec<InstrumentId>> {
    let http_client = LighterHttpClient::new(LIGHTER_ENVIRONMENT, None, 60, None)?;
    let mut instruments = http_client
        .request_binary_option_instruments(config)
        .await?;

    let now = get_atomic_clock_realtime().get_time_ns();
    instruments.retain(|instrument| {
        instrument.activation_ns().is_some_and(|ns| ns <= now)
            && instrument.expiration_ns().is_some_and(|ns| ns > now)
            && instrument.info().is_some_and(|info| {
                info.get_str("status") == Some("active") && info.get_bool("is_frozen") != Some(true)
            })
    });

    instruments.sort_by_key(Instrument::expiration_ns);
    instruments.truncate(MAX_MARKETS);
    anyhow::ensure!(
        !instruments.is_empty(),
        "No open binary option markets match {config:?}"
    );

    Ok(instruments.iter().map(Instrument::id).collect())
}
