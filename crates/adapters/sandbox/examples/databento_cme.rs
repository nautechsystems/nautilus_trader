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

//! Sandbox example for Databento live data with CME simulated execution.
//!
//! This example demonstrates paper trading against live CME futures data from Databento
//! using the sandbox execution client for order simulation.
//!
//! Edit the constants below to change the target instrument, account, and order size.
//!
//! Run with: `cargo run --example databento-cme-sandbox --package nautilus-sandbox --features example-databento`
//!
//! Required credential environment variables:
//! - `DATABENTO_API_KEY`

use std::path::PathBuf;

use nautilus_common::enums::Environment;
use nautilus_core::env::get_env_var;
use nautilus_databento::{data::DatabentoDataClientConfig, factories::DatabentoDataClientFactory};
use nautilus_execution::{
    matching_engine::config::OrderPriorityResetPolicy,
    models::fee::{FeeModelAny, MakerTakerFeeModel},
};
use nautilus_live::node::LiveNode;
use nautilus_model::{
    enums::{AccountType, BookType, OmsType},
    identifiers::{AccountId, ClientId, InstrumentId, StrategyId, TraderId, Venue},
    types::{Currency, Money, Quantity},
};
use nautilus_sandbox::{SandboxExecutionClientConfig, SandboxExecutionClientFactory};
use nautilus_testkit::testers::{ExecTester, ExecTesterConfig};
use nautilus_trading::strategy::StrategyConfig;
use rust_decimal::Decimal;

// WARNING: With `DRY_RUN = false`, this tester submits orders to the configured
// environment and may use real funds. Set `DRY_RUN = true` to connect without
// submitting orders or sending shutdown cancel/close commands.
const DRY_RUN: bool = false;
const TRADER_ID: &str = "SANDBOX-001";
const NODE_NAME: &str = "DATABENTO-CME-SANDBOX";
const VENUE: &str = "XCME";
const ACCOUNT_ID: &str = "XCME-SANDBOX-001";
const STRATEGY_ID: &str = "SANDBOX_TESTER-001";
const CLIENT_ID: &str = "DATABENTO";
const INSTRUMENT_ID: &str = "ESM26.XCME";
const ORDER_QTY: &str = "1";
const STARTING_BALANCE: f64 = 1_000_000.0;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    dotenvy::dotenv().ok();

    let environment = Environment::Live;
    let trader_id = TraderId::from(TRADER_ID);
    let node_name = NODE_NAME.to_string();

    let api_key = get_env_var("DATABENTO_API_KEY")?;

    let publishers_filepath = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("databento")
        .join("publishers.json");

    if !publishers_filepath.exists() {
        println!(
            "WARNING: Publishers file not found at: {}",
            publishers_filepath.display()
        );
    }

    let databento_config = DatabentoDataClientConfig::new(
        api_key,
        publishers_filepath,
        true, // use_exchange_as_venue
        true, // bars_timestamp_on_close
    );

    let xcme_venue = Venue::new(VENUE);
    let account_id = AccountId::from(ACCOUNT_ID);
    let usd = Currency::USD();
    let starting_balance = Money::new(STARTING_BALANCE, usd);

    let sandbox_config = SandboxExecutionClientConfig {
        account_id,
        venue: xcme_venue,
        starting_balances: vec![starting_balance],
        base_currency: Some(usd),
        oms_type: OmsType::Netting,
        account_type: AccountType::Margin,
        default_leverage: Decimal::ONE,
        leverages: ahash::AHashMap::new(),
        book_type: BookType::L1_MBP,
        fill_model: None,
        fee_model: Some(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero())),
        margin_model: None,
        latency_model: None,
        frozen_account: false,
        bar_execution: true,
        trade_execution: false,
        reject_stop_orders: true,
        support_gtd_orders: true,
        support_contingent_orders: true,
        use_position_ids: true,
        use_random_ids: false,
        use_reduce_only: true,
        queue_position: false,
        liquidity_consumption: false,
        bar_adaptive_high_low_ordering: false,
        use_market_order_acks: false,
        oto_full_trigger: false,
        price_protection_points: 0,
        order_priority_reset_policy: OrderPriorityResetPolicy::PriceChange,
        liquidation_enabled: false,
        liquidation_trigger_ratio: 1.0,
        liquidation_cancel_open_orders: true,
    };

    let databento_factory = DatabentoDataClientFactory::new();
    let sandbox_factory = SandboxExecutionClientFactory::new();

    let mut node = LiveNode::builder(trader_id, environment)?
        .with_name(node_name)
        .with_load_state(false)
        .with_save_state(false)
        .add_data_client(
            None,
            Box::new(databento_factory),
            Box::new(databento_config),
        )?
        .add_simulated_exec_client(
            Some(VENUE.to_string()),
            Box::new(sandbox_factory),
            Box::new(sandbox_config),
        )?
        .with_delay_post_stop_secs(2)
        .build()?;

    let instrument_id = InstrumentId::from(INSTRUMENT_ID);
    let client_id = ClientId::new(CLIENT_ID);
    let order_qty = Quantity::from(ORDER_QTY);

    let tester_config = ExecTesterConfig::builder()
        .base(StrategyConfig {
            strategy_id: Some(StrategyId::from(STRATEGY_ID)),
            use_uuid_client_order_ids: true,
            ..Default::default()
        })
        .instrument_id(instrument_id)
        .client_id(client_id)
        .order_qty(order_qty)
        .dry_run(DRY_RUN)
        .build()?;

    let tester = ExecTester::new(tester_config);

    node.add_strategy(tester)?;
    node.run().await?;

    Ok(())
}
