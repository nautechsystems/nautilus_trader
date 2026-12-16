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

//! Observes linear BTC USDC options and the BTC USDC perpetual on Deribit testnet.
//!
//! Observe without using exported credentials:
//! `bash scripts/strip-adapter-env.bash cargo run -p nautilus-deribit --example deribit-delta-neutral --features examples`.
//! Omit the wrapper when running with credentials. The option amount is in BTC per leg.
//! Set `EXECUTE_ORDERS` to enable reconciliation and trading with a dedicated account.
//! Existing positions can trigger hedge orders even with `ENTER_STRANGLE` disabled.
//! Stopping the node leaves positions open.

use nautilus_common::enums::Environment;
use nautilus_deribit::{
    common::{consts::DERIBIT_CLIENT_ID, enums::DeribitEnvironment},
    config::{DeribitDataClientConfig, DeribitExecutionClientConfig},
    factories::{DeribitDataClientFactory, DeribitExecutionClientFactory},
    http::models::DeribitProductType,
};
use nautilus_live::node::LiveNode;
use nautilus_model::identifiers::{AccountId, InstrumentId, TraderId};
use nautilus_trading::examples::strategies::delta_neutral_vol::{
    DeltaNeutralVol, DeltaNeutralVolConfig,
};

const DERIBIT_ENVIRONMENT: DeribitEnvironment = DeribitEnvironment::Testnet;
const TRADER_ID: &str = "TESTER-001";
const ACCOUNT_ID: &str = "DERIBIT-001";
const NODE_NAME: &str = "DERIBIT-DELTA-NEUTRAL-001";

const OPTION_FAMILY: &str = "BTC";
const HEDGE_INSTRUMENT_ID: &str = "BTC_USDC-PERPETUAL.DERIBIT";

const OPTION_AMOUNT_BTC: u64 = 1;
const REHEDGE_DELTA_THRESHOLD: f64 = 0.5;
const REHEDGE_INTERVAL_SECS: u64 = 30;
const EXECUTE_ORDERS: bool = false;
const ENTER_STRANGLE: bool = false;
const ENTRY_PREMIUM_OFFSET_TICKS: i32 = 1;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if EXECUTE_ORDERS {
        dotenvy::dotenv().ok();
    }

    let environment = Environment::Live;
    let trader_id = TraderId::from(TRADER_ID);
    let client_id = *DERIBIT_CLIENT_ID;

    let data_config = DeribitDataClientConfig {
        environment: DERIBIT_ENVIRONMENT,
        product_types: vec![DeribitProductType::Option, DeribitProductType::Future],
        ..Default::default()
    };

    let data_factory = DeribitDataClientFactory::new();

    let hedge_instrument_id = InstrumentId::from(HEDGE_INSTRUMENT_ID);

    let strategy_config = DeltaNeutralVolConfig::builder()
        .option_family(OPTION_FAMILY.to_string())
        .hedge_instrument_id(hedge_instrument_id)
        .client_id(client_id)
        .contracts(OPTION_AMOUNT_BTC)
        .rehedge_delta_threshold(REHEDGE_DELTA_THRESHOLD)
        .rehedge_interval_secs(REHEDGE_INTERVAL_SECS)
        .enter_strangle(EXECUTE_ORDERS && ENTER_STRANGLE)
        .entry_premium_offset_ticks(ENTRY_PREMIUM_OFFSET_TICKS)
        .build();

    let strategy = DeltaNeutralVol::new(strategy_config);

    let mut builder = LiveNode::builder(trader_id, environment)?
        .with_name(NODE_NAME.to_string())
        .add_data_client(None, Box::new(data_factory), Box::new(data_config))?
        .with_reconciliation(EXECUTE_ORDERS)
        // Let rate-limited ticker unsubscriptions drain before disconnect
        .with_delay_post_stop_secs(15);

    if EXECUTE_ORDERS {
        let account_id = AccountId::from(ACCOUNT_ID);

        let exec_config = DeribitExecutionClientConfig {
            environment: DERIBIT_ENVIRONMENT,
            product_types: vec![DeribitProductType::Option, DeribitProductType::Future],
            account_id,
            ..Default::default()
        };

        let exec_factory = DeribitExecutionClientFactory::new();
        builder = builder.add_exec_client(None, Box::new(exec_factory), Box::new(exec_config))?;
    }

    let mut node = builder.build()?;
    node.add_strategy(strategy)?;
    node.run().await?;

    Ok(())
}
