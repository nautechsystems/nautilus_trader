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

//! Observes BTC options and the inverse BTC-USD swap on OKX demo.
//!
//! Run with `cargo run -p nautilus-okx --example okx-delta-neutral --features examples`.
//! Set `EXECUTE_ORDERS` to enable reconciliation and trading with a dedicated account.
//! Existing positions can trigger hedge orders even with `ENTER_STRANGLE` disabled.
//! Stopping the node leaves positions open.

use nautilus_common::enums::Environment;
use nautilus_live::node::LiveNode;
use nautilus_model::identifiers::{AccountId, InstrumentId, TraderId};
use nautilus_okx::{
    common::{
        consts::OKX_CLIENT_ID,
        enums::{OKXEnvironment, OKXInstrumentType},
    },
    config::{OKXDataClientConfig, OKXExecutionClientConfig},
    factories::{OKXDataClientFactory, OKXExecutionClientFactory},
};
use nautilus_trading::examples::strategies::delta_neutral_vol::{
    DeltaNeutralVol, DeltaNeutralVolConfig,
};

const OKX_ENVIRONMENT: OKXEnvironment = OKXEnvironment::Demo;
const TRADER_ID: &str = "TESTER-001";
const ACCOUNT_ID: &str = "OKX-001";
const NODE_NAME: &str = "OKX-DELTA-NEUTRAL-001";

const OPTION_FAMILY: &str = "BTC";
const INSTRUMENT_FAMILY: &str = "BTC-USD";
const HEDGE_INSTRUMENT_ID: &str = "BTC-USD-SWAP.OKX";

const EXECUTE_ORDERS: bool = false;
const ENTER_STRANGLE: bool = false;
const TARGET_CALL_DELTA: f64 = 0.20;
const TARGET_PUT_DELTA: f64 = -0.20;
const CONTRACTS: u64 = 1;
const REHEDGE_DELTA_THRESHOLD: f64 = 0.005;
const REHEDGE_INTERVAL_SECS: u64 = 30;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if EXECUTE_ORDERS {
        dotenvy::dotenv().ok();
    }

    let environment = Environment::Live;
    let okx_environment = OKX_ENVIRONMENT;
    let trader_id = TraderId::from(TRADER_ID);
    let client_id = *OKX_CLIENT_ID;
    let hedge_instrument_id = InstrumentId::from(HEDGE_INSTRUMENT_ID);

    let data_config = OKXDataClientConfig {
        instrument_types: vec![OKXInstrumentType::Option, OKXInstrumentType::Swap],
        instrument_families: Some(vec![INSTRUMENT_FAMILY.to_string()]),
        environment: okx_environment,
        ..Default::default()
    };

    let data_factory = OKXDataClientFactory::new();

    let mut strategy_config = DeltaNeutralVolConfig::builder()
        .option_family(OPTION_FAMILY.to_string())
        .hedge_instrument_id(hedge_instrument_id)
        .client_id(client_id)
        .target_call_delta(TARGET_CALL_DELTA)
        .target_put_delta(TARGET_PUT_DELTA)
        .contracts(CONTRACTS)
        .rehedge_delta_threshold(REHEDGE_DELTA_THRESHOLD)
        .rehedge_interval_secs(REHEDGE_INTERVAL_SECS)
        .enter_strangle(EXECUTE_ORDERS && ENTER_STRANGLE)
        .build();

    // OKX forbids hyphens in client order IDs
    strategy_config.base.use_hyphens_in_client_order_ids = false;

    let strategy = DeltaNeutralVol::new(strategy_config);

    let mut builder = LiveNode::builder(trader_id, environment)?
        .with_name(NODE_NAME.to_string())
        .add_data_client(None, Box::new(data_factory), Box::new(data_config))?
        .with_reconciliation(EXECUTE_ORDERS)
        .with_delay_post_stop_secs(5);

    if EXECUTE_ORDERS {
        let account_id = AccountId::from(ACCOUNT_ID);

        let exec_config = OKXExecutionClientConfig {
            account_id,
            instrument_types: vec![OKXInstrumentType::Option, OKXInstrumentType::Swap],
            instrument_families: Some(vec![INSTRUMENT_FAMILY.to_string()]),
            environment: okx_environment,
            ..Default::default()
        };

        let exec_factory = OKXExecutionClientFactory::new();
        builder = builder.add_exec_client(None, Box::new(exec_factory), Box::new(exec_config))?;
    }

    let mut node = builder.build()?;
    node.add_strategy(strategy)?;
    node.run().await?;

    Ok(())
}
