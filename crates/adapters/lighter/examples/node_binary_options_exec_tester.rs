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

//! Example demonstrating live execution testing with Lighter Core binary options.
//!
//! Requests the open markets that match the constants below and trades the first to expire that has
//! more than `MIN_SECS_TO_EXPIRY` seconds left.
//! All prices are in YES terms: a buy opens YES exposure and a sell opens NO exposure.
//!
//! The defaults select Verdict markets on Lighter Testnet. To trade the native ETH Up/Down series
//! with real funds, set `LIGHTER_ENVIRONMENT` to `LighterEnvironment::Mainnet`,
//! `CREATOR_ACCOUNT_INDEX` to `None`, and `TAG` to `Some("eth-updown-15m")`.
//!
//! Run with: `cargo run --example lighter-binary-options-exec-tester --package nautilus-lighter --features examples`
//!
//! Required credential environment variable prefixes:
//! - Lighter Mainnet: `LIGHTER_*`
//! - Lighter Testnet: `LIGHTER_TESTNET_*`
//!
//! Each namespace supplies `ACCOUNT_INDEX`, `API_KEY_INDEX`, and `API_SECRET`.

use log::LevelFilter;
use nautilus_common::{enums::Environment, logging::logger::LoggerConfig};
use nautilus_core::{DurationNanos, time::get_atomic_clock_realtime};
use nautilus_lighter::{
    common::{consts::LIGHTER, enums::LighterEnvironment},
    config::{LighterBinaryOptionsConfig, LighterDataClientConfig, LighterExecutionClientConfig},
    factories::{LighterDataClientFactory, LighterExecutionClientFactory},
    http::client::LighterHttpClient,
};
use nautilus_live::{config::LiveExecutionEngineConfig, node::LiveNode};
use nautilus_model::{
    enums::TimeInForce,
    identifiers::{AccountId, ClientId, InstrumentId, StrategyId, TraderId},
    instruments::Instrument,
    types::Quantity,
};
use nautilus_testkit::testers::{ExecTester, ExecTesterConfig};
use nautilus_trading::strategy::StrategyConfig;

// WARNING: With `DRY_RUN = false`, this tester submits orders to the configured
// environment and may use real funds. Set `DRY_RUN = true` to connect without
// submitting orders or sending shutdown cancel/close commands.
const DRY_RUN: bool = false;
const LIGHTER_ENVIRONMENT: LighterEnvironment = LighterEnvironment::Testnet;
const CREATOR_ACCOUNT_INDEX: Option<u64> = Some(11); // Verdict on Lighter Testnet
const TAG: Option<&str> = None;
const MIN_SECS_TO_EXPIRY: u64 = 300;
const TRADER_ID: &str = "TESTER-001";
const ACCOUNT_ID: &str = "LIGHTER-001";
const NODE_NAME: &str = "LIGHTER-BINARY-OPTIONS-EXEC-TESTER-001";
const STRATEGY_ID: &str = "EXEC_TESTER-001";
const ORDER_QTY: &str = "5"; // Lighter Mainnet Up/Down minimum

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    dotenvy::dotenv().ok();

    let environment = Environment::Live;
    let trader_id = TraderId::from(TRADER_ID);
    let account_id = AccountId::from(ACCOUNT_ID);
    let node_name = NODE_NAME.to_string();
    let client_id = ClientId::new(LIGHTER);

    let binary_options = LighterBinaryOptionsConfig::builder()
        .maybe_creator_account_index(CREATOR_ACCOUNT_INDEX)
        .maybe_tag(TAG.map(str::to_string))
        .build();
    let instrument_id = request_open_instrument_id(&binary_options).await?;

    let data_config = LighterDataClientConfig::builder()
        .environment(LIGHTER_ENVIRONMENT)
        .binary_options(binary_options.clone())
        .build();

    let exec_config = LighterExecutionClientConfig::builder()
        .account_id(account_id)
        .environment(LIGHTER_ENVIRONMENT)
        .binary_options(binary_options)
        .build();

    let data_factory = LighterDataClientFactory::new();
    let exec_factory = LighterExecutionClientFactory::new();

    let log_config = LoggerConfig {
        stdout_level: LevelFilter::Info,
        ..Default::default()
    };

    let exec_engine_config = LiveExecutionEngineConfig {
        reconciliation_lookback_mins: Some(60),
        reconciliation_instrument_ids: Some(vec![instrument_id.to_string()]),
        open_check_interval_secs: Some(10.0),
        position_check_interval_secs: Some(30.0),
        ..Default::default()
    };

    let mut node = LiveNode::builder(trader_id, environment)?
        .with_name(node_name)
        .with_logging(log_config)
        .with_exec_engine_config(exec_engine_config)
        .add_data_client(
            Some(LIGHTER.to_string()),
            Box::new(data_factory),
            Box::new(data_config),
        )?
        .add_exec_client(
            Some(LIGHTER.to_string()),
            Box::new(exec_factory),
            Box::new(exec_config),
        )?
        .with_reconciliation(true)
        .with_delay_post_stop_secs(5)
        .build()?;

    let order_qty = Quantity::from(ORDER_QTY);

    let tester_config = ExecTesterConfig::builder()
        .base(StrategyConfig {
            strategy_id: Some(StrategyId::from(STRATEGY_ID)),
            external_order_instrument_ids: Some(vec![instrument_id]),
            ..Default::default()
        })
        .instrument_id(instrument_id)
        .client_id(client_id)
        .order_qty(order_qty)
        .dry_run(DRY_RUN)
        .open_position_on_start_qty(order_qty.as_decimal()) // Negate to open NO exposure
        .open_position_on_first_quote(true)
        .open_position_time_in_force(TimeInForce::Ioc)
        .enable_limit_buys(true)
        .enable_limit_sells(true)
        .tob_offset_ticks(5)
        .clamp_to_instrument_price_range(true)
        .use_post_only(true)
        .cancel_orders_on_stop(true)
        .close_positions_on_stop(true)
        .close_positions_time_in_force(TimeInForce::Ioc)
        .reduce_only_on_stop(false) // Lighter binary options reject reduce-only orders
        .log_data(false)
        .build()?;

    node.add_strategy(ExecTester::new(tester_config))?;
    node.run().await?;

    Ok(())
}

async fn request_open_instrument_id(
    config: &LighterBinaryOptionsConfig,
) -> anyhow::Result<InstrumentId> {
    let http_client = LighterHttpClient::new(LIGHTER_ENVIRONMENT, None, 60, None)?;
    let instruments = http_client
        .request_binary_option_instruments(config)
        .await?;

    let now = get_atomic_clock_realtime().get_time_ns();
    let min_expiration = now + DurationNanos::from_secs(MIN_SECS_TO_EXPIRY);

    instruments
        .iter()
        .filter(|instrument| {
            instrument.activation_ns().is_some_and(|ns| ns <= now)
                && instrument
                    .expiration_ns()
                    .is_some_and(|ns| ns > min_expiration)
                && instrument.info().is_some_and(|info| {
                    info.get_str("status") == Some("active")
                        && info.get_bool("is_frozen") != Some(true)
                })
        })
        .min_by_key(|instrument| instrument.expiration_ns())
        .map(Instrument::id)
        .ok_or_else(|| anyhow::anyhow!("No open binary option market matches {config:?}"))
}
