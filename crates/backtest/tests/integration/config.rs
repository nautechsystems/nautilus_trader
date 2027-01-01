// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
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

use ahash::AHashMap;
use nautilus_backtest::config::{
    BacktestDataConfig, BacktestEngineConfig, BacktestRunConfig, BacktestVenueConfig,
    SimulatedVenueConfig,
};
use nautilus_common::{config::ConfigError, logging::logger::LoggerConfig};
#[cfg(feature = "streaming")]
use nautilus_core::string::secret::{REDACTED, SecretString};
use nautilus_core::{Params, UnixNanos};
use nautilus_execution::{
    matching_engine::config::OrderPriorityResetPolicy,
    models::fee::{FeeModelAny, MakerTakerFeeModel},
};
use nautilus_model::{
    data::{BarSpecification, NautilusDataType},
    enums::{AccountType, BarAggregation, BookType, OmsType, PriceType},
    identifiers::{InstrumentId, Venue},
    instruments::NautilusInstrumentType,
    types::Money,
};
#[cfg(feature = "streaming")]
use nautilus_persistence::config::{CatalogBackendType, CatalogCompression, DataCatalogConfig};
use nautilus_system::config::NautilusKernelConfig;
use rstest::rstest;
use rust_decimal::Decimal;
use ustr::Ustr;

macro_rules! minimal_builder {
    () => {
        BacktestVenueConfig::builder()
            .name("SIM")
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
    };
}

macro_rules! data_builder {
    ($data_type:expr, $catalog_path:expr) => {{
        let builder = BacktestDataConfig::builder().data_type($data_type);
        #[cfg(feature = "streaming")]
        let builder = builder.catalog(DataCatalogConfig::new($catalog_path, None, None));
        builder
    }};
}

macro_rules! minimal_sim_builder {
    () => {
        SimulatedVenueConfig::builder()
            .venue(Venue::from("SIM"))
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
            .starting_balances(vec![Money::from("1_000_000 USD")])
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
    };
}

fn minimal_venue() -> BacktestVenueConfig {
    minimal_builder!().build().unwrap()
}

#[rstest]
#[case(false, false, false)]
#[case(false, true, true)]
#[case(true, false, true)]
#[case(true, true, true)]
fn test_engine_logging_bypass(
    #[case] engine_bypass: bool,
    #[case] logger_bypass: bool,
    #[case] expected_bypass: bool,
) {
    let logging = LoggerConfig {
        bypass_logging: logger_bypass,
        ..Default::default()
    };

    let config = BacktestEngineConfig::builder()
        .bypass_logging(engine_bypass)
        .logging(logging)
        .build();

    assert_eq!(config.logging().bypass_logging, expected_bypass);
}

#[rstest]
#[case(NautilusDataType::OrderBookDelta)]
#[case(NautilusDataType::OrderBookDepth)]
#[case(NautilusDataType::QuoteTick)]
#[case(NautilusDataType::TradeTick)]
#[case(NautilusDataType::Bar)]
#[case(NautilusDataType::MarkPriceUpdate)]
#[case(NautilusDataType::IndexPriceUpdate)]
#[case(NautilusDataType::FundingRateUpdate)]
#[case(NautilusDataType::OptionGreeks)]
#[case(NautilusDataType::InstrumentStatus)]
#[case(NautilusDataType::InstrumentClose)]
#[case(NautilusDataType::Instrument)]
fn test_data_config_accepts_supported_family(#[case] data_type: NautilusDataType) {
    let config = data_builder!(data_type.clone(), "/tmp/catalog".to_string())
        .instrument_id(InstrumentId::from("ETH/USDT.BINANCE"))
        .build()
        .unwrap();

    assert_eq!(config.data_type(), &data_type);
}

#[rstest]
#[case(NautilusDataType::Custom { type_name: "Signal".to_string() })]
fn test_data_config_rejects_unsupported_family(#[case] data_type: NautilusDataType) {
    let error = data_builder!(data_type.clone(), "/tmp/catalog".to_string())
        .instrument_id(InstrumentId::from("ETH/USDT.BINANCE"))
        .build()
        .unwrap_err();

    assert_eq!(
        error,
        ConfigError::unsupported_value(
            "data_type",
            format!("{data_type} is not supported by BacktestDataConfig"),
        ),
    );
}

#[rstest]
fn test_venue_config_defaults() {
    let config = minimal_builder!()
        .starting_balances(vec!["1_000_000 USD".to_string()])
        .build()
        .unwrap();

    assert_eq!(config.name(), Ustr::from("SIM"));
    assert_eq!(config.oms_type(), OmsType::Netting);
    assert_eq!(config.account_type(), AccountType::Margin);
    assert_eq!(config.book_type(), BookType::L1_MBP);
    assert_eq!(config.default_leverage(), None);
    assert!(!config.routing());
    assert!(!config.frozen_account());
    assert!(config.reject_stop_orders());
    assert!(config.support_gtd_orders());
    assert!(config.support_contingent_orders());
    assert!(config.use_position_ids());
    assert!(!config.use_random_ids());
    assert!(config.use_reduce_only());
    assert!(config.use_message_queue());
    assert!(config.defer_option_settlement());
    assert!(config.bar_execution());
    assert!(!config.bar_adaptive_high_low_ordering());
    assert!(config.trade_execution());
    assert!(!config.use_market_order_acks());
    assert!(!config.liquidity_consumption());
    assert!(!config.allow_cash_borrowing());
    assert_eq!(config.price_protection_points(), 0);
    assert_eq!(
        config.order_priority_reset_policy(),
        OrderPriorityResetPolicy::PriceChange
    );
}

#[rstest]
fn test_order_priority_reset_policy_builder_override() {
    assert_eq!(
        minimal_sim_builder!()
            .build()
            .unwrap()
            .order_priority_reset_policy,
        OrderPriorityResetPolicy::PriceChange
    );
    let config = minimal_builder!()
        .order_priority_reset_policy(OrderPriorityResetPolicy::AnyModify)
        .build()
        .unwrap();
    assert_eq!(
        config.order_priority_reset_policy(),
        OrderPriorityResetPolicy::AnyModify
    );
}

#[rstest]
fn test_empty_name_rejected() {
    let result = BacktestVenueConfig::builder()
        .name("")
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .build();
    assert!(matches!(result, Err(ConfigError::EmptyField { field }) if field == "name"));
}

#[rstest]
#[case("   ")]
#[case("vénue")]
fn test_invalid_venue_name_rejected(#[case] name: &str) {
    let result = BacktestVenueConfig::builder()
        .name(name)
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .build();
    assert!(matches!(result, Err(ConfigError::InvalidValue { field, .. }) if field == "name"));
}

#[rstest]
#[case(Decimal::ZERO)]
#[case(Decimal::from(-1))]
fn test_non_positive_default_leverage_rejected(#[case] leverage: Decimal) {
    let result = minimal_builder!().default_leverage(leverage).build();
    assert!(matches!(result, Err(ConfigError::Range { field, .. }) if field == "default_leverage"));
}

#[rstest]
fn test_non_positive_instrument_leverage_rejected() {
    let mut leverages = AHashMap::new();
    leverages.insert(InstrumentId::from("ESZ21.GLBX"), Decimal::ZERO);
    let result = minimal_builder!().leverages(leverages).build();
    assert!(matches!(result, Err(ConfigError::Range { field, .. }) if field == "leverages"));
}

#[rstest]
#[case(Decimal::ZERO)]
#[case(Decimal::from(-1))]
fn test_simulated_non_positive_instrument_leverage_rejected(#[case] leverage: Decimal) {
    let mut leverages = AHashMap::new();
    leverages.insert(InstrumentId::from("ESZ21.GLBX"), leverage);
    let result = minimal_sim_builder!().leverages(leverages).build();
    assert!(matches!(result, Err(ConfigError::Range { field, .. }) if field == "leverages"));
}

#[rstest]
#[case(0.0)]
#[case(-1.0)]
#[case(f64::INFINITY)]
#[case(f64::NAN)]
fn test_invalid_liquidation_trigger_ratio_rejected(#[case] ratio: f64) {
    let result = minimal_builder!().liquidation_trigger_ratio(ratio).build();
    assert!(
        matches!(result, Err(ConfigError::Range { field, .. }) if field == "liquidation_trigger_ratio")
    );
}

#[rstest]
fn test_unparsable_starting_balance_rejected() {
    let result = minimal_builder!()
        .starting_balances(vec!["not a balance".to_string()])
        .build();
    assert!(
        matches!(result, Err(ConfigError::InvalidFormat { field, .. }) if field == "starting_balances")
    );
}

#[rstest]
fn test_multiple_violations_collected() {
    let result = BacktestVenueConfig::builder()
        .name("")
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .default_leverage(Decimal::ZERO)
        .starting_balances(vec!["bad".to_string()])
        .build();

    let ConfigError::Multiple { errors } = result.unwrap_err() else {
        panic!("expected ConfigError::Multiple");
    };

    assert_eq!(errors.len(), 3);
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ConfigError::EmptyField { field } if field == "name"))
    );
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ConfigError::Range { field, .. } if field == "default_leverage"))
    );
    assert!(errors.iter().any(
        |e| matches!(e, ConfigError::InvalidFormat { field, .. } if field == "starting_balances")
    ));
}

#[rstest]
fn test_data_config_preserves_instrument_type_and_params() {
    let params = Params::new(indexmap::IndexMap::from([(
        "snapshot_id".to_string(),
        serde_json::json!(42),
    )]));

    let config = data_builder!(NautilusDataType::Instrument, "/tmp/catalog".to_string())
        .instrument_id(InstrumentId::from("AAPL.XNAS"))
        .instrument_type(NautilusInstrumentType::Equity)
        .params(params.clone())
        .build()
        .unwrap();

    assert_eq!(
        config.instrument_type(),
        Some(NautilusInstrumentType::Equity)
    );
    assert_eq!(config.params(), Some(&params));
}

#[rstest]
fn test_data_config_rejects_instrument_type_for_non_instrument_data() {
    let result = data_builder!(NautilusDataType::QuoteTick, "/tmp/catalog".to_string())
        .instrument_id(InstrumentId::from("EUR/USD.SIM"))
        .instrument_type(NautilusInstrumentType::Equity)
        .build();
    assert!(matches!(
        result,
        Err(ConfigError::Dependency { field, depends_on, .. })
            if field == "instrument_type" && depends_on == "data_type"
    ));
}

#[rstest]
fn test_data_config_rejects_optimize_file_loading_in_params() {
    let params = Params::new(indexmap::IndexMap::from([(
        "optimize_file_loading".to_string(),
        serde_json::json!(true),
    )]));

    let result = data_builder!(NautilusDataType::QuoteTick, "/tmp/catalog".to_string())
        .instrument_id(InstrumentId::from("EUR/USD.SIM"))
        .params(params)
        .build();
    assert!(matches!(
        result,
        Err(ConfigError::InvalidValue { field, .. }) if field == "params"
    ));
}

#[rstest]
fn test_data_config_rejects_only_last_in_params_for_instrument_data() {
    let params = Params::new(indexmap::IndexMap::from([(
        "only_last".to_string(),
        serde_json::json!(true),
    )]));

    let result = data_builder!(NautilusDataType::Instrument, "/tmp/catalog".to_string())
        .instrument_id(InstrumentId::from("AAPL.XNAS"))
        .params(params)
        .build();
    assert!(matches!(
        result,
        Err(ConfigError::InvalidValue { field, .. }) if field == "params"
    ));
}

#[cfg(feature = "streaming")]
#[rstest]
#[case("")]
#[case("   ")]
fn test_empty_catalog_path_rejected(#[case] catalog_path: &str) {
    let result = data_builder!(NautilusDataType::QuoteTick, catalog_path.to_string())
        .instrument_id(InstrumentId::from("ETH/USDT.BINANCE"))
        .build();
    assert!(matches!(result, Err(ConfigError::EmptyField { field }) if field == "catalog.path"));
}

#[rstest]
fn test_inverted_time_range_rejected() {
    let result = data_builder!(NautilusDataType::QuoteTick, "/tmp/catalog".to_string())
        .instrument_id(InstrumentId::from("ETH/USDT.BINANCE"))
        .start_time(UnixNanos::from(5_000_000_000_u64))
        .end_time(UnixNanos::from(1_000_000_000_u64))
        .build();
    assert!(matches!(result, Err(ConfigError::Range { field, .. }) if field == "start_time"));
}

#[rstest]
fn test_equal_time_range_accepted() {
    let result = data_builder!(NautilusDataType::QuoteTick, "/tmp/catalog".to_string())
        .instrument_id(InstrumentId::from("ETH/USDT.BINANCE"))
        .start_time(UnixNanos::from(1_000_000_000_u64))
        .end_time(UnixNanos::from(1_000_000_000_u64))
        .build();
    assert!(result.is_ok());
}

#[rstest]
fn test_missing_identifier_rejected() {
    let result = data_builder!(NautilusDataType::QuoteTick, "/tmp/catalog".to_string()).build();
    assert!(matches!(result, Err(ConfigError::RequiredOneOf { fields }) if fields.len() == 3));
}

#[rstest]
fn test_empty_instrument_ids_rejected() {
    let result = data_builder!(NautilusDataType::QuoteTick, "/tmp/catalog".to_string())
        .instrument_ids(vec![])
        .build();
    assert!(matches!(result, Err(ConfigError::RequiredOneOf { .. })));
}

#[rstest]
fn test_bar_types_satisfies_identifier_requirement() {
    let result = data_builder!(NautilusDataType::Bar, "/tmp/catalog".to_string())
        .bar_types(vec!["ETH/USDT.BINANCE-1-MINUTE-LAST-EXTERNAL".to_string()])
        .build();
    assert!(result.is_ok());
}

#[rstest]
#[case::instrument_only(None)]
#[case::with_bar_types(Some(vec!["BTC/USDT.BINANCE-1-MINUTE-LAST-EXTERNAL".to_string()]))]
fn test_data_config_query_identifiers_simple(#[case] bar_types: Option<Vec<String>>) {
    let instrument_id = InstrumentId::from("ETH/USDT.BINANCE");
    let config = data_builder!(NautilusDataType::QuoteTick, "/tmp/catalog".to_string())
        .instrument_id(instrument_id)
        .maybe_bar_types(bar_types)
        .build()
        .unwrap();

    assert_eq!(
        config.query_identifiers().unwrap(),
        vec!["ETH/USDT.BINANCE"]
    );
    assert_eq!(config.get_instrument_ids().unwrap(), [instrument_id]);
}

#[rstest]
#[case::bar_types_absent(None)]
#[case::bar_types_empty(Some(vec![]))]
fn test_data_config_query_identifiers_bar_with_spec(#[case] bar_types: Option<Vec<String>>) {
    let instrument_id = InstrumentId::from("ETH/USDT.BINANCE");
    let bar_spec = BarSpecification::new(1, BarAggregation::Minute, PriceType::Last);

    let config = data_builder!(NautilusDataType::Bar, "/tmp/catalog".to_string())
        .instrument_id(instrument_id)
        .bar_spec(bar_spec)
        .maybe_bar_types(bar_types)
        .build()
        .unwrap();

    assert_eq!(
        config.query_identifiers().unwrap(),
        vec!["ETH/USDT.BINANCE-1-MINUTE-LAST-EXTERNAL"]
    );
    assert_eq!(config.get_instrument_ids().unwrap(), [instrument_id]);
}

#[rstest]
fn test_data_config_query_identifiers_explicit_bar_types() {
    let config = data_builder!(NautilusDataType::Bar, "/tmp/catalog".to_string())
        .bar_types(vec![
            "ETH/USDT.BINANCE-1-MINUTE-LAST-EXTERNAL".to_string(),
            "BTC/USDT.BINANCE-1-MINUTE-LAST-EXTERNAL".to_string(),
        ])
        .build()
        .unwrap();

    assert_eq!(
        config.query_identifiers().unwrap(),
        [
            "ETH/USDT.BINANCE-1-MINUTE-LAST-EXTERNAL",
            "BTC/USDT.BINANCE-1-MINUTE-LAST-EXTERNAL",
        ],
    );
    assert_eq!(
        config.get_instrument_ids().unwrap(),
        [
            InstrumentId::from("ETH/USDT.BINANCE"),
            InstrumentId::from("BTC/USDT.BINANCE"),
        ],
    );
}

#[rstest]
#[case::quotes(NautilusDataType::QuoteTick, None, ["ETH/USDT.BINANCE", "BTC/USDT.BINANCE"])]
#[case::quotes_ignore_bar_spec(
    NautilusDataType::QuoteTick,
    Some(BarSpecification::new(1, BarAggregation::Minute, PriceType::Last)),
    ["ETH/USDT.BINANCE", "BTC/USDT.BINANCE"]
)]
#[case::bars(
    NautilusDataType::Bar,
    Some(BarSpecification::new(1, BarAggregation::Minute, PriceType::Last)),
    [
        "ETH/USDT.BINANCE-1-MINUTE-LAST-EXTERNAL",
        "BTC/USDT.BINANCE-1-MINUTE-LAST-EXTERNAL",
    ]
)]
fn test_data_config_query_identifiers_multiple_instruments(
    #[case] data_type: NautilusDataType,
    #[case] bar_spec: Option<BarSpecification>,
    #[case] expected: [&str; 2],
) {
    let id1 = InstrumentId::from("ETH/USDT.BINANCE");
    let id2 = InstrumentId::from("BTC/USDT.BINANCE");
    let config = data_builder!(data_type, "/tmp/catalog".to_string())
        .instrument_ids(vec![id1, id2])
        .maybe_bar_spec(bar_spec)
        .build()
        .unwrap();

    assert_eq!(config.query_identifiers().unwrap(), expected);
    assert_eq!(config.get_instrument_ids().unwrap(), [id1, id2]);
}

#[rstest]
fn test_get_instrument_ids_from_composite_bar_types() {
    let config = data_builder!(NautilusDataType::Bar, "/tmp/catalog".to_string())
        .bar_types(vec![
            "ETH/USDT.BINANCE-1-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL".to_string(),
        ])
        .build()
        .unwrap();

    assert_eq!(
        config.get_instrument_ids().unwrap(),
        [InstrumentId::from("ETH/USDT.BINANCE")]
    );
}

#[rstest]
#[case::bar_types_only(None)]
#[case::with_instrument(Some(InstrumentId::from("ETH/USDT.BINANCE")))]
fn test_get_instrument_ids_rejects_invalid_bar_types(#[case] instrument_id: Option<InstrumentId>) {
    let config = data_builder!(NautilusDataType::Bar, "/tmp/catalog".to_string())
        .maybe_instrument_id(instrument_id)
        .bar_types(vec!["not-a-valid-bar-type".to_string()])
        .build()
        .unwrap();

    let error = config.get_instrument_ids().unwrap_err();
    assert_eq!(
        error.to_string(),
        "Invalid bar type string: 'not-a-valid-bar-type'"
    );
}

#[rstest]
fn test_data_config_multiple_violations_collected() {
    let result = data_builder!(NautilusDataType::QuoteTick, String::new())
        .start_time(UnixNanos::from(5_000_000_000_u64))
        .end_time(UnixNanos::from(1_000_000_000_u64))
        .build();

    let ConfigError::Multiple { errors } = result.unwrap_err() else {
        panic!("expected ConfigError::Multiple");
    };

    assert_eq!(errors.len(), 2 + usize::from(cfg!(feature = "streaming")));
}

#[cfg(feature = "streaming")]
#[rstest]
#[case::local("/data/catalog", "file", "file:///data/catalog")]
#[case::object_store("bucket/history", "s3", "s3://bucket/history")]
fn test_data_config_preserves_catalog_connection_settings(
    #[case] path: &str,
    #[case] protocol: &str,
    #[case] uri: &str,
) {
    let options = AHashMap::from([("region".to_string(), SecretString::from("ap-southeast-2"))]);

    let params = Params::new(indexmap::IndexMap::from([(
        "snapshot_id".to_string(),
        serde_json::json!(7),
    )]));

    let catalog = DataCatalogConfig::builder()
        .path(path.to_string())
        .name("history".to_string())
        .fs_protocol(protocol.to_string())
        .catalog_backend(CatalogBackendType::External("Research".to_string()))
        .batch_size(512)
        .compression(CatalogCompression::Snappy)
        .max_row_group_size(2048)
        .params(params.clone())
        .fs_rust_storage_options(options.clone())
        .read_only(true)
        .build()
        .unwrap();
    let config = BacktestDataConfig::builder()
        .data_type(NautilusDataType::QuoteTick)
        .catalog(catalog.clone())
        .instrument_id(InstrumentId::from("ETH/USDT.BINANCE"))
        .build()
        .unwrap();
    let connect = config.catalog().connect_config();

    assert_eq!(config.catalog(), &catalog);
    assert_eq!(config.catalog().fs_rust_storage_options(), Some(&options));
    assert_eq!(connect.uri, uri);
    assert_eq!(
        connect.storage_options,
        Some(AHashMap::from([(
            "region".to_string(),
            "ap-southeast-2".to_string()
        )]))
    );
    assert_eq!(connect.batch_size, Some(512));
    assert_eq!(connect.compression, Some(CatalogCompression::Snappy));
    assert_eq!(connect.max_row_group_size, Some(2048));
    assert_eq!(connect.params, Some(params));
}

#[cfg(feature = "streaming")]
#[rstest]
#[case::batch_size("batch_size")]
#[case::row_group("max_row_group_size")]
fn test_data_config_validates_deserialized_catalog(#[case] field: &str) {
    let catalog: DataCatalogConfig = serde_json::from_value(serde_json::json!({
        "path": "/data/catalog",
        (field): 0,
    }))
    .unwrap();
    let error = BacktestDataConfig::builder()
        .data_type(NautilusDataType::QuoteTick)
        .catalog(catalog)
        .instrument_id(InstrumentId::from("ETH/USDT.BINANCE"))
        .build()
        .unwrap_err();

    assert_eq!(
        error,
        ConfigError::range(
            field,
            "must be a positive number of rows; omit the field for the backend default",
        )
    );
}

#[cfg(feature = "streaming")]
#[rstest]
fn test_data_config_debug_redacts_storage_option_values() {
    let catalog = DataCatalogConfig::builder()
        .path("/tmp/catalog".to_string())
        .fs_rust_storage_options(AHashMap::from([(
            "aws_secret_access_key".to_string(),
            SecretString::from("rust-secret-sentinel"),
        )]))
        .build()
        .unwrap();
    let config = BacktestDataConfig::builder()
        .data_type(NautilusDataType::QuoteTick)
        .catalog(catalog)
        .instrument_id(InstrumentId::from("ETH/USDT.BINANCE"))
        .build()
        .unwrap();

    let debug_output = format!("{config:?}");

    assert!(!debug_output.contains("rust-secret-sentinel"));
    assert!(debug_output.contains(&format!(
        "fs_rust_storage_options: Some({{\"aws_secret_access_key\": {REDACTED}}})"
    )));
}

#[rstest]
#[case::default_and_override(Some(Decimal::from(5)))]
#[case::override_only(None)]
fn test_minimal_sim_config_is_valid(#[case] default_leverage: Option<Decimal>) {
    let mut leverages = AHashMap::new();
    leverages.insert(InstrumentId::from("ESZ21.GLBX"), Decimal::from(10));
    let config = minimal_sim_builder!()
        .maybe_default_leverage(default_leverage)
        .leverages(leverages)
        .build()
        .unwrap();
    assert!(config.defer_option_settlement);
}

#[rstest]
fn test_empty_starting_balances_rejected() {
    let result = SimulatedVenueConfig::builder()
        .venue(Venue::from("SIM"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build();
    assert!(
        matches!(result, Err(ConfigError::EmptyField { field }) if field == "starting_balances")
    );
}

#[rstest]
#[case(Decimal::ZERO)]
#[case(Decimal::from(-1))]
fn test_non_positive_sim_default_leverage_rejected(#[case] leverage: Decimal) {
    let result = minimal_sim_builder!().default_leverage(leverage).build();
    assert!(matches!(result, Err(ConfigError::Range { field, .. }) if field == "default_leverage"));
}

#[rstest]
#[case(0.0)]
#[case(-1.0)]
#[case(f64::INFINITY)]
#[case(f64::NAN)]
fn test_invalid_sim_liquidation_trigger_ratio_rejected(#[case] ratio: f64) {
    let result = minimal_sim_builder!()
        .liquidation_trigger_ratio(ratio)
        .build();
    assert!(
        matches!(result, Err(ConfigError::Range { field, .. }) if field == "liquidation_trigger_ratio")
    );
}

#[rstest]
fn test_run_config_id_generation_and_custom_override() {
    let generated = BacktestRunConfig::builder()
        .venues(vec![minimal_venue()])
        .data(vec![])
        .build()
        .unwrap();
    assert!(!generated.id().is_empty());

    let custom = BacktestRunConfig::builder()
        .id("my-run-001".to_string())
        .venues(vec![minimal_venue()])
        .data(vec![])
        .build()
        .unwrap();
    assert_eq!(custom.id(), "my-run-001");
}

#[rstest]
fn test_run_config_requires_venues() {
    let result = BacktestRunConfig::builder()
        .venues(vec![])
        .data(vec![])
        .build();
    assert!(matches!(result, Err(ConfigError::EmptyField { field }) if field == "venues"));
}

#[rstest]
fn test_run_config_inverted_time_range_rejected() {
    let result = BacktestRunConfig::builder()
        .venues(vec![minimal_venue()])
        .data(vec![])
        .start(UnixNanos::from(5_000_000_000_u64))
        .end(UnixNanos::from(1_000_000_000_u64))
        .build();
    assert!(matches!(result, Err(ConfigError::Range { field, .. }) if field == "start"));
}

#[rstest]
fn test_run_config_equal_time_range_accepted() {
    let result = BacktestRunConfig::builder()
        .venues(vec![minimal_venue()])
        .data(vec![])
        .start(UnixNanos::from(1_000_000_000_u64))
        .end(UnixNanos::from(1_000_000_000_u64))
        .build();
    assert!(result.is_ok());
}

#[rstest]
fn test_run_config_accepts_chunk_size() {
    let config = BacktestRunConfig::builder()
        .venues(vec![minimal_venue()])
        .data(vec![])
        .chunk_size(10)
        .build()
        .unwrap();
    assert_eq!(config.chunk_size(), Some(10));
}

#[rstest]
fn test_run_config_zero_chunk_size_rejected() {
    let result = BacktestRunConfig::builder()
        .venues(vec![minimal_venue()])
        .data(vec![])
        .chunk_size(0)
        .build();

    assert!(matches!(result, Err(ConfigError::Range { field, .. }) if field == "chunk_size"));
}

#[rstest]
fn test_run_config_multiple_violations_collected() {
    let result = BacktestRunConfig::builder()
        .venues(vec![])
        .data(vec![])
        .start(UnixNanos::from(5_000_000_000_u64))
        .end(UnixNanos::from(1_000_000_000_u64))
        .build();

    let ConfigError::Multiple { errors } = result.unwrap_err() else {
        panic!("expected ConfigError::Multiple");
    };

    assert_eq!(errors.len(), 2);
}
