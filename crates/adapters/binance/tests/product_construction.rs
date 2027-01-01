// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  you may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

//! Public constructor and factory tests for Binance client product selection.

use std::{cell::RefCell, rc::Rc};

use nautilus_binance::{
    common::{
        consts::BINANCE_VENUE,
        enums::{BinanceEnvironment, BinanceProductType},
    },
    config::{BinanceDataClientConfig, BinanceExecutionClientConfig, BinanceSpotMarketDataMode},
    factories::{BinanceDataClientFactory, BinanceExecutionClientFactory},
    futures::data::BinanceFuturesDataClient,
    spot::{data::BinanceSpotDataClient, execution::BinanceSpotExecutionClient},
};
use nautilus_common::{
    cache::{Cache, CacheView},
    clients::{DataClient, ExecutionClient},
    clock::VirtualClock,
    factories::{DataClientFactory, ExecutionClientFactory},
    live::runner::set_data_event_sender,
};
use nautilus_live::ExecutionClientCore;
use nautilus_model::{
    enums::{AccountType, OmsType},
    identifiers::{AccountId, ClientId, TraderId},
};
use rstest::rstest;

const CLIENT_ID: &str = "BINANCE-TEST";
const TRADER_ID: &str = "TRADER-001";
const INVALID_PROXY: &str = "invalid proxy URL";

#[rstest]
#[case::margin(BinanceProductType::Margin, false)]
#[case::usdm(BinanceProductType::UsdM, false)]
#[case::usdm_raw(BinanceProductType::UsdM, true)]
#[case::coinm(BinanceProductType::CoinM, false)]
#[case::options(BinanceProductType::Options, false)]
fn test_spot_data_rejects_non_spot_product(
    #[case] product_type: BinanceProductType,
    #[case] use_usdm_raw_trades: bool,
) {
    let config = BinanceDataClientConfig {
        product_type,
        environment: BinanceEnvironment::Testnet,
        spot_market_data_mode: BinanceSpotMarketDataMode::Sbe,
        proxy_url: Some(INVALID_PROXY.into()),
        use_usdm_raw_trades,
        ..Default::default()
    };

    let result = BinanceSpotDataClient::new(ClientId::from(CLIENT_ID), config);

    assert_eq!(
        result.expect_err("expected product error").to_string(),
        format!("BinanceSpotDataClient requires Spot product type, was {product_type:?}")
    );
}

#[rstest]
#[case::margin(BinanceProductType::Margin)]
#[case::usdm(BinanceProductType::UsdM)]
#[case::coinm(BinanceProductType::CoinM)]
#[case::options(BinanceProductType::Options)]
fn test_spot_execution_rejects_non_spot_product(#[case] product_type: BinanceProductType) {
    let config = BinanceExecutionClientConfig {
        product_type,
        environment: BinanceEnvironment::Testnet,
        proxy_url: Some(INVALID_PROXY.into()),
        ..Default::default()
    };

    let cache = Rc::new(RefCell::new(Cache::default()));
    let core = spot_execution_core(config.account_id, cache.into());
    let result = BinanceSpotExecutionClient::new(core, config);

    assert_eq!(
        result.expect_err("expected product error").to_string(),
        format!("BinanceSpotExecutionClient requires Spot product type, was {product_type:?}")
    );
}

#[rstest]
fn test_futures_data_rejects_spot_product() {
    let product_type = BinanceProductType::Spot;

    let config = BinanceDataClientConfig {
        product_type,
        environment: BinanceEnvironment::Testnet,
        proxy_url: Some(INVALID_PROXY.into()),
        ..Default::default()
    };

    let result = BinanceFuturesDataClient::new(ClientId::from(CLIENT_ID), config, product_type);

    assert_eq!(
        result.expect_err("expected product error").to_string(),
        "BinanceFuturesDataClient requires UsdM or CoinM product type, was Spot"
    );
}

#[rstest]
#[case::spot_config(BinanceProductType::Spot, BinanceProductType::UsdM, false)]
#[case::usdm_config(BinanceProductType::UsdM, BinanceProductType::CoinM, false)]
#[case::usdm_raw_config(BinanceProductType::UsdM, BinanceProductType::CoinM, true)]
#[case::coinm_config(BinanceProductType::CoinM, BinanceProductType::UsdM, false)]
fn test_futures_data_rejects_conflicting_products(
    #[case] configured_product: BinanceProductType,
    #[case] product_type: BinanceProductType,
    #[case] use_usdm_raw_trades: bool,
) {
    let config = BinanceDataClientConfig {
        product_type: configured_product,
        environment: BinanceEnvironment::Testnet,
        proxy_url: Some(INVALID_PROXY.into()),
        use_usdm_raw_trades,
        ..Default::default()
    };

    let result = BinanceFuturesDataClient::new(ClientId::from(CLIENT_ID), config, product_type);

    assert_eq!(
        result.expect_err("expected product error").to_string(),
        format!(
            "BinanceFuturesDataClient product type {product_type:?} does not match config.product_type {configured_product:?}"
        )
    );
}

#[rstest]
fn test_coinm_data_rejects_usdm_raw_trades() {
    let product_type = BinanceProductType::CoinM;

    let config = BinanceDataClientConfig {
        product_type,
        environment: BinanceEnvironment::Testnet,
        proxy_url: Some(INVALID_PROXY.into()),
        use_usdm_raw_trades: true,
        ..Default::default()
    };

    let result = BinanceFuturesDataClient::new(ClientId::from(CLIENT_ID), config, product_type);

    assert_eq!(
        result.expect_err("expected raw trade error").to_string(),
        "use_usdm_raw_trades supports USD-M Futures clients only"
    );
}

#[rstest]
#[case::spot(BinanceProductType::Spot, BinanceSpotMarketDataMode::Json)]
#[case::sbe(BinanceProductType::Spot, BinanceSpotMarketDataMode::Sbe)]
#[case::usdm(BinanceProductType::UsdM, BinanceSpotMarketDataMode::Json)]
#[case::coinm(BinanceProductType::CoinM, BinanceSpotMarketDataMode::Json)]
fn test_data_client_rejects_blank_credentials(
    #[case] product_type: BinanceProductType,
    #[case] spot_market_data_mode: BinanceSpotMarketDataMode,
    #[values("", " \t")] blank: &str,
) {
    let config = BinanceDataClientConfig {
        product_type,
        spot_market_data_mode,
        api_key: Some("test-key".into()),
        api_secret: Some(blank.into()),
        proxy_url: Some(INVALID_PROXY.into()),
        ..Default::default()
    };

    let cache = Rc::new(RefCell::new(Cache::default()));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let result = BinanceDataClientFactory::new().create(CLIENT_ID, &config, cache.into(), clock);

    assert_eq!(
        result.err().expect("expected credential error").to_string(),
        "`api_secret` must not be blank"
    );
}

#[rstest]
#[case::spot(BinanceProductType::Spot, false)]
#[case::usdm(BinanceProductType::UsdM, false)]
#[case::usdm_raw(BinanceProductType::UsdM, true)]
#[case::coinm(BinanceProductType::CoinM, false)]
fn test_matching_data_product_construction(
    #[case] product_type: BinanceProductType,
    #[case] use_usdm_raw_trades: bool,
) {
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(sender);
    let client_id = ClientId::from(CLIENT_ID);

    let config = BinanceDataClientConfig {
        product_type,
        environment: BinanceEnvironment::Testnet,
        spot_market_data_mode: BinanceSpotMarketDataMode::Json,
        use_usdm_raw_trades,
        ..Default::default()
    };

    let direct: Box<dyn DataClient> = if product_type == BinanceProductType::Spot {
        let client = BinanceSpotDataClient::new(client_id, config.clone()).unwrap();
        Box::new(client)
    } else {
        let client =
            BinanceFuturesDataClient::new(client_id, config.clone(), product_type).unwrap();
        Box::new(client)
    };

    let factory = BinanceDataClientFactory::new();
    let cache = Rc::new(RefCell::new(Cache::default()));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let created = factory
        .create(CLIENT_ID, &config, cache.into(), clock)
        .unwrap();

    for client in [direct, created] {
        assert_eq!(client.client_id(), client_id);
        assert_eq!(client.venue(), Some(*BINANCE_VENUE));
        assert!(client.is_disconnected());
    }
}

#[rstest]
fn test_matching_spot_execution_product_construction() {
    let account_id = AccountId::from("BINANCE-058");

    let config = BinanceExecutionClientConfig {
        account_id,
        product_type: BinanceProductType::Spot,
        environment: BinanceEnvironment::Testnet,
        api_key: Some("test_key".into()),
        api_secret: Some("test_secret".into()),
        ..Default::default()
    };

    let cache = Rc::new(RefCell::new(Cache::default()));
    let core = spot_execution_core(account_id, cache.clone().into());
    let direct = BinanceSpotExecutionClient::new(core, config.clone()).unwrap();
    let factory = BinanceExecutionClientFactory::new();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let trader_id = TraderId::from(TRADER_ID);
    let created = factory
        .create(trader_id, CLIENT_ID, &config, cache.into(), clock)
        .unwrap();
    let direct: &dyn ExecutionClient = &direct;
    let client_id = ClientId::from(CLIENT_ID);

    for client in [direct, created.as_ref()] {
        assert_eq!(client.client_id(), client_id);
        assert_eq!(client.account_id(), account_id);
        assert_eq!(client.venue(), *BINANCE_VENUE);
        assert_eq!(client.oms_type(), OmsType::Hedging);
        assert!(!client.is_connected());
    }
}

fn spot_execution_core(account_id: AccountId, cache: CacheView) -> ExecutionClientCore {
    ExecutionClientCore::new(
        TraderId::from(TRADER_ID),
        ClientId::from(CLIENT_ID),
        *BINANCE_VENUE,
        OmsType::Hedging,
        account_id,
        AccountType::Cash,
        None,
        cache,
    )
}
