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

use std::{cell::RefCell, io::ErrorKind, net::TcpListener, rc::Rc};

use nautilus_common::{cache::Cache, config::ConfigError, live::runner::replace_data_event_sender};
use nautilus_core::string::secret::REDACTED;
use nautilus_live::ExecutionClientCore;
use nautilus_model::{
    enums::{AccountType, OmsType},
    identifiers::{AccountId, ClientId, TraderId, Venue},
};
use nautilus_okx::{
    common::enums::{OKXContractType, OKXEnvironment, OKXInstrumentType, OKXRegion},
    config::{OKXDataClientConfig, OKXExecutionClientConfig},
    data::OKXDataClient,
    execution::OKXExecutionClient,
    http::client::{OKXHttpClient, OKXRawHttpClient},
};
use rstest::rstest;

const ANY_DISCOVERY_ERROR: &str = "ANY cannot be used for instrument discovery. Choose SPOT, MARGIN, SWAP, FUTURES, OPTION, or EVENTS";
const EVENTS_EXECUTION_ERROR: &str = "OKX EVENTS execution is disabled";

#[rstest]
#[case::empty(vec![], false)]
#[case::distinct(vec![OKXInstrumentType::Spot, OKXInstrumentType::Swap], false)]
#[case::adjacent(vec![OKXInstrumentType::Swap, OKXInstrumentType::Swap], true)]
#[case::separated(vec![OKXInstrumentType::Swap, OKXInstrumentType::Spot, OKXInstrumentType::Swap], true)]
fn test_config_duplicate_types(#[case] values: Vec<OKXInstrumentType>, #[case] duplicate: bool) {
    let data = OKXDataClientConfig {
        instrument_types: values.clone(),
        ..Default::default()
    };

    let execution = OKXExecutionClientConfig {
        instrument_types: values.clone(),
        ..Default::default()
    };

    let expected = if duplicate {
        Err(ConfigError::duplicate("instrument_types", None))
    } else {
        Ok(())
    };

    let data_result = data.validate();
    let execution_result = execution.validate();

    assert_eq!(data_result, expected);
    assert_eq!(execution_result, expected);
    assert_eq!(data.instrument_types, values);
    assert_eq!(execution.instrument_types, values);
}

const DATA_API_KEY: &str = "okx-data-api-key-sentinel";
const DATA_API_SECRET: &str = "okx-data-api-secret-sentinel";
const DATA_API_PASSPHRASE: &str = "okx-data-api-passphrase-sentinel";
const EXEC_API_KEY: &str = "okx-exec-api-key-sentinel";
const EXEC_API_SECRET: &str = "okx-exec-api-secret-sentinel";
const EXEC_API_PASSPHRASE: &str = "okx-exec-api-passphrase-sentinel";

#[rstest]
fn test_data_config_debug_redacts_credentials() {
    let config = OKXDataClientConfig {
        api_key: Some(DATA_API_KEY.into()),
        api_secret: Some(DATA_API_SECRET.into()),
        api_passphrase: Some(DATA_API_PASSPHRASE.into()),
        environment: OKXEnvironment::Demo,
        http_timeout_secs: 71,
        ..Default::default()
    };

    let debug_output = format!("{config:?}");
    let redacted = format!("Some({REDACTED})");

    assert!(!debug_output.contains(DATA_API_KEY));
    assert!(!debug_output.contains(DATA_API_SECRET));
    assert!(!debug_output.contains(DATA_API_PASSPHRASE));
    assert!(debug_output.contains(&format!("api_key: {redacted}")));
    assert!(debug_output.contains(&format!("api_secret: {redacted}")));
    assert!(debug_output.contains(&format!("api_passphrase: {redacted}")));
    assert!(debug_output.contains("environment: Demo"));
    assert!(debug_output.contains("http_timeout_secs: 71"));
}

#[rstest]
fn test_exec_config_debug_redacts_credentials() {
    let config = OKXExecutionClientConfig {
        account_id: AccountId::from("OKX-042"),
        api_key: Some(EXEC_API_KEY.into()),
        api_secret: Some(EXEC_API_SECRET.into()),
        api_passphrase: Some(EXEC_API_PASSPHRASE.into()),
        max_retries: 13,
        ..Default::default()
    };

    let debug_output = format!("{config:?}");
    let redacted = format!("Some({REDACTED})");

    assert!(!debug_output.contains(EXEC_API_KEY));
    assert!(!debug_output.contains(EXEC_API_SECRET));
    assert!(!debug_output.contains(EXEC_API_PASSPHRASE));
    assert!(debug_output.contains(&format!("api_key: {redacted}")));
    assert!(debug_output.contains(&format!("api_secret: {redacted}")));
    assert!(debug_output.contains(&format!("api_passphrase: {redacted}")));
    assert!(debug_output.contains("OKX-042"));
    assert!(debug_output.contains("max_retries: 13"));
}

#[rstest]
fn test_config_debug_handles_unset_and_partial_credentials() {
    let data_debug = format!("{:?}", OKXDataClientConfig::default());
    let exec_debug = format!(
        "{:?}",
        OKXExecutionClientConfig {
            api_secret: Some(String::new().into()),
            ..Default::default()
        }
    );

    assert!(data_debug.contains("api_key: None"));
    assert!(data_debug.contains("api_secret: None"));
    assert!(data_debug.contains("api_passphrase: None"));
    assert!(exec_debug.contains("api_key: None"));
    assert!(exec_debug.contains(&format!("api_secret: Some({REDACTED})")));
    assert!(exec_debug.contains("api_passphrase: None"));
}

#[rstest]
fn test_data_config_toml_minimal() {
    let config: OKXDataClientConfig = toml::from_str(
        r#"
environment = "demo"
instrument_types = ["SPOT", "SWAP"]
http_timeout_secs = 90
"#,
    )
    .unwrap();

    assert_eq!(config.environment, OKXEnvironment::Demo);
    assert_eq!(
        config.instrument_types,
        vec![OKXInstrumentType::Spot, OKXInstrumentType::Swap]
    );
    assert_eq!(config.http_timeout_secs, 90);
    assert!(!config.load_spreads);
    assert_eq!(config.book_stale_check_interval_secs, 5);
    assert_eq!(config.book_stale_threshold_secs, 30);
    assert_eq!(config.book_snapshot_timeout_secs, 10);
}

#[rstest]
fn test_data_config_toml_load_spreads() {
    let config: OKXDataClientConfig = toml::from_str(
        "
load_spreads = true
",
    )
    .unwrap();

    assert!(config.load_spreads);
}

#[rstest]
fn test_data_config_toml_book_stale_settings() {
    let config: OKXDataClientConfig = toml::from_str(
        "
book_stale_check_interval_secs = 2
book_stale_threshold_secs = 7
book_snapshot_timeout_secs = 4
",
    )
    .unwrap();

    assert_eq!(config.book_stale_check_interval_secs, 2);
    assert_eq!(config.book_stale_threshold_secs, 7);
    assert_eq!(config.book_snapshot_timeout_secs, 4);
}

#[rstest]
fn test_exec_config_toml_empty_uses_defaults() {
    let config: OKXExecutionClientConfig = toml::from_str("").unwrap();
    let expected = OKXExecutionClientConfig::default();
    assert_eq!(config.account_id, expected.account_id);
    assert_eq!(config.environment, expected.environment);
    assert_eq!(config.instrument_types, expected.instrument_types);
    assert_eq!(config.http_timeout_secs, expected.http_timeout_secs);
    assert_eq!(config.load_spreads, expected.load_spreads);
    assert_eq!(config.use_mm_mass_cancel, expected.use_mm_mass_cancel);
    assert_eq!(config.max_reconciliation_history_pages, None);
    assert_eq!(config.transport_backend, expected.transport_backend);
    assert!(!config.use_spot_position_reports);
    assert_eq!(config.spot_positions_quote_currency, "USDT");
}

#[rstest]
fn test_exec_config_toml_spot_position_reports() {
    let config: OKXExecutionClientConfig = toml::from_str(
        "
use_spot_position_reports = true
spot_positions_quote_currency = \"USDC\"
",
    )
    .unwrap();

    assert!(config.use_spot_position_reports);
    assert_eq!(config.spot_positions_quote_currency, "USDC");
    assert_eq!(config.validate(), Ok(()));
}

#[rstest]
#[case(0)]
#[case(3)]
#[case(51)]
#[case(u32::MAX)]
fn test_exec_config_toml_history_pages(#[case] pages: u32) {
    let config: OKXExecutionClientConfig =
        toml::from_str(&format!("max_reconciliation_history_pages = {pages}\n")).unwrap();
    let serialized = toml::Value::try_from(&config).unwrap();
    let roundtrip: OKXExecutionClientConfig = serialized.try_into().unwrap();

    assert_eq!(config.max_reconciliation_history_pages, Some(pages));
    assert_eq!(roundtrip.max_reconciliation_history_pages, Some(pages));
    assert_eq!(
        OKXExecutionClientConfig::default().max_reconciliation_history_pages,
        None
    );
}

#[rstest]
fn test_exec_config_toml_rejects_removed_fills_channel_key() {
    // use_fills_channel was removed: strict decoding must reject stale configs
    let result: Result<OKXExecutionClientConfig, _> = toml::from_str("use_fills_channel = true\n");
    assert!(result.is_err());
}

#[rstest]
fn test_exec_config_toml_load_spreads() {
    let config: OKXExecutionClientConfig = toml::from_str(
        "
load_spreads = true
",
    )
    .unwrap();

    assert!(config.load_spreads);
}

#[rstest]
fn test_data_config_default_region_is_global() {
    let config = OKXDataClientConfig::default();

    assert_eq!(config.region, OKXRegion::Global);
    assert_eq!(config.http_base_url(), "https://www.okx.com");
    assert_eq!(config.ws_public_url(), "wss://ws.okx.com/ws/v5/public");
}

#[rstest]
fn test_data_config_eea_region_urls() {
    let config = OKXDataClientConfig::builder()
        .region(OKXRegion::Eea)
        .build();

    assert_eq!(config.http_base_url(), "https://eea.okx.com");
    assert_eq!(config.ws_public_url(), "wss://wseea.okx.com/ws/v5/public");
    assert_eq!(
        config.ws_business_url(),
        "wss://wseea.okx.com/ws/v5/business"
    );
}

#[rstest]
fn test_exec_config_eea_region_urls() {
    let config = OKXExecutionClientConfig::builder()
        .region(OKXRegion::Eea)
        .build();

    assert_eq!(config.http_base_url(), "https://eea.okx.com");
    assert_eq!(config.ws_private_url(), "wss://wseea.okx.com/ws/v5/private");
    assert_eq!(
        config.ws_business_url(),
        "wss://wseea.okx.com/ws/v5/business"
    );
}

#[rstest]
fn test_config_region_override_takes_precedence() {
    let config = OKXDataClientConfig::builder()
        .region(OKXRegion::Eea)
        .environment(OKXEnvironment::Demo)
        .base_url_http("https://custom.proxy".to_string())
        .base_url_ws_public("wss://public.proxy:8443/ws/v5/public".to_string())
        .base_url_ws_business("wss://data.proxy:9443/ws/v5/business".to_string())
        .build();

    assert_eq!(config.http_base_url(), "https://custom.proxy");
    assert_eq!(
        config.ws_public_url(),
        "wss://public.proxy:8443/ws/v5/public"
    );
    assert_eq!(
        config.ws_business_url(),
        "wss://data.proxy:9443/ws/v5/business"
    );
}

#[rstest]
fn test_exec_config_region_override_takes_precedence() {
    let config = OKXExecutionClientConfig::builder()
        .region(OKXRegion::Us)
        .environment(OKXEnvironment::Demo)
        .base_url_ws_private("wss://private.proxy:8443/ws/v5/private".to_string())
        .base_url_ws_business("wss://execution.proxy:9443/ws/v5/business".to_string())
        .build();

    assert_eq!(
        config.ws_private_url(),
        "wss://private.proxy:8443/ws/v5/private"
    );
    assert_eq!(
        config.ws_business_url(),
        "wss://execution.proxy:9443/ws/v5/business"
    );
}

#[rstest]
fn test_data_config_toml_region() {
    let config: OKXDataClientConfig = toml::from_str(
        r#"
region = "eea"
"#,
    )
    .unwrap();

    assert_eq!(config.region, OKXRegion::Eea);
}

#[rstest]
fn test_exec_config_auth_timeout_secs() {
    assert_eq!(OKXExecutionClientConfig::default().auth_timeout_secs, None);

    let exec = OKXExecutionClientConfig::builder()
        .auth_timeout_secs(4)
        .build();
    assert_eq!(exec.auth_timeout_secs, Some(4));

    let exec: OKXExecutionClientConfig = toml::from_str("auth_timeout_secs = 8\n").unwrap();
    assert_eq!(exec.auth_timeout_secs, Some(8));
}

#[rstest]
#[case("contract_types")]
#[case("instrument_families")]
fn test_optional_selection_duplicates(#[case] field: &str) {
    let contract_types = (field == "contract_types").then(|| {
        vec![
            OKXContractType::Linear,
            OKXContractType::Inverse,
            OKXContractType::Linear,
        ]
    });

    let instrument_families = (field == "instrument_families").then(|| {
        vec![
            "BTC-USDT".to_string(),
            "ETH-USDT".to_string(),
            "BTC-USDT".to_string(),
        ]
    });

    let data = OKXDataClientConfig {
        contract_types: contract_types.clone(),
        instrument_families: instrument_families.clone(),
        ..Default::default()
    };

    let execution = OKXExecutionClientConfig {
        contract_types,
        instrument_families,
        ..Default::default()
    };

    let expected = Err(ConfigError::duplicate(field, None));

    assert_eq!(data.validate(), expected);
    assert_eq!(execution.validate(), expected);
}

#[rstest]
#[case::empty(vec![], None, true)]
#[case::spot(vec![OKXInstrumentType::Spot], None, true)]
#[case::margin(vec![OKXInstrumentType::Margin], None, true)]
#[case::swap(vec![OKXInstrumentType::Swap], None, true)]
#[case::futures(vec![OKXInstrumentType::Futures], None, true)]
#[case::option(vec![OKXInstrumentType::Option], Some("BTC-USD"), true)]
#[case::events(vec![OKXInstrumentType::Events], Some("BTC-ABOVE-DAILY"), true)]
#[case::spot_events(vec![OKXInstrumentType::Spot, OKXInstrumentType::Events], None, true)]
#[case::any(vec![OKXInstrumentType::Any], None, false)]
#[case::mixed(vec![OKXInstrumentType::Swap, OKXInstrumentType::Any], None, false)]
fn test_config_instrument_selections(
    #[case] instrument_types: Vec<OKXInstrumentType>,
    #[case] family: Option<&str>,
    #[case] valid: bool,
) {
    let instrument_families = family.map(|family| vec![family.to_string()]);
    let data = OKXDataClientConfig::builder()
        .instrument_types(instrument_types.clone())
        .maybe_instrument_families(instrument_families.clone())
        .build();
    let execution = OKXExecutionClientConfig::builder()
        .instrument_types(instrument_types.clone())
        .maybe_instrument_families(instrument_families.clone())
        .build();

    let serialized = toml::Value::try_from(&instrument_types).unwrap();
    let mut selection = toml::Table::new();
    selection.insert("instrument_types".to_string(), serialized);

    if let Some(families) = &instrument_families {
        let serialized = toml::Value::try_from(families).unwrap();
        selection.insert("instrument_families".to_string(), serialized);
    }

    let data_decoded: OKXDataClientConfig = selection.clone().try_into().unwrap();
    let execution_decoded: OKXExecutionClientConfig = selection.try_into().unwrap();

    let expected = if valid {
        Ok(())
    } else {
        Err(ConfigError::unsupported_value(
            "instrument_types",
            ANY_DISCOVERY_ERROR,
        ))
    };

    for config in [data, data_decoded] {
        assert_eq!(config.instrument_types, instrument_types);
        assert_eq!(config.instrument_families, instrument_families);
        assert_eq!(config.validate(), expected);
    }

    let expected = if instrument_types.contains(&OKXInstrumentType::Events) {
        Err(ConfigError::unsupported_value(
            "instrument_types",
            EVENTS_EXECUTION_ERROR,
        ))
    } else {
        expected
    };

    for config in [execution, execution_decoded] {
        assert_eq!(config.instrument_types, instrument_types);
        assert_eq!(config.instrument_families, instrument_families);
        assert_eq!(config.validate(), expected);
    }
}

#[rstest]
#[case::any(vec![OKXInstrumentType::Any], Some(ConfigError::unsupported_value("instrument_types", ANY_DISCOVERY_ERROR)))]
#[case::mixed(vec![OKXInstrumentType::Swap, OKXInstrumentType::Any], Some(ConfigError::unsupported_value("instrument_types", ANY_DISCOVERY_ERROR)))]
#[case::duplicate(vec![OKXInstrumentType::Swap, OKXInstrumentType::Swap], Some(ConfigError::duplicate("instrument_types", None)))]
#[case::concrete(vec![OKXInstrumentType::Spot, OKXInstrumentType::Swap], None)]
#[case::events(vec![OKXInstrumentType::Events], Some(ConfigError::unsupported_value("instrument_types", EVENTS_EXECUTION_ERROR)))]
#[case::spot_events(vec![OKXInstrumentType::Spot, OKXInstrumentType::Events], Some(ConfigError::unsupported_value("instrument_types", EVENTS_EXECUTION_ERROR)))]
fn test_client_validates_instrument_selection_before_network(
    #[case] instrument_types: Vec<OKXInstrumentType>,
    #[case] expected_error: Option<ConfigError>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let http_url = format!("http://{addr}");
    let ws_url = format!("ws://{addr}");
    let client_id = ClientId::from("OKX");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);

    let data_error = if instrument_types.contains(&OKXInstrumentType::Events) {
        None
    } else {
        expected_error.as_ref()
    };

    let data = OKXDataClientConfig {
        instrument_types: instrument_types.clone(),
        base_url_http: Some(http_url.clone()),
        base_url_ws_public: Some(ws_url.clone()),
        base_url_ws_business: Some(ws_url.clone()),
        ..Default::default()
    };

    let core = ExecutionClientCore::new(
        TraderId::from("TESTER-001"),
        client_id,
        Venue::from("OKX"),
        OmsType::Netting,
        AccountId::from("OKX-001"),
        AccountType::Margin,
        None,
        Rc::new(RefCell::new(Cache::default())),
    );

    // Fail credential setup if it runs before instrument selection validation
    let api_key = if expected_error.is_some() {
        ""
    } else {
        "test_key"
    };

    let execution = OKXExecutionClientConfig {
        instrument_types,
        base_url_http: Some(http_url),
        base_url_ws_private: Some(ws_url.clone()),
        base_url_ws_business: Some(ws_url),
        api_key: Some(api_key.into()),
        api_secret: Some("test_secret".into()),
        api_passphrase: Some("test_passphrase".into()),
        ..Default::default()
    };

    let data_result = OKXDataClient::new(client_id, data).map(|_| ());
    let execution_result = OKXExecutionClient::new(core, execution).map(|_| ());

    for (result, expected) in [
        (data_result, data_error),
        (execution_result, expected_error.as_ref()),
    ] {
        if let Some(expected) = expected {
            let error = result.expect_err("invalid selection must prevent client construction");
            assert_eq!(error.downcast_ref::<ConfigError>(), Some(expected));
        } else {
            result.expect("valid selection must allow client construction");
        }
    }

    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[rstest]
#[case(0, 10_000, "retry_delay_initial_ms")]
#[case(2_000, 1_000, "retry_delay_max_ms")]
#[case(1_000, u64::MAX, "retry_delay_max_ms")]
fn test_config_rejects_invalid_retry_delays(
    #[case] initial: u64,
    #[case] maximum: u64,
    #[case] field: &str,
) {
    let data = OKXDataClientConfig {
        retry_delay_initial_ms: initial,
        retry_delay_max_ms: maximum,
        ..Default::default()
    };

    let execution = OKXExecutionClientConfig {
        retry_delay_initial_ms: initial,
        retry_delay_max_ms: maximum,
        ..Default::default()
    };

    for result in [data.validate(), execution.validate()] {
        let ConfigError::Range { field: actual, .. } =
            result.expect_err("invalid retries must fail validation")
        else {
            panic!("Expected a range error")
        };

        assert_eq!(actual, field);
    }
}

#[rstest]
#[case(None, true)]
#[case(Some(1), true)]
#[case(Some(5_000), true)]
#[case(Some(9_999_999_999_999), true)]
#[case(Some(0), false)]
#[case(Some(10_000_000_000_000), false)]
#[case(Some(u64::MAX), false)]
fn test_exec_config_validates_order_request_ttl(
    #[case] order_request_ttl_ms: Option<u64>,
    #[case] is_valid: bool,
) {
    let config = OKXExecutionClientConfig {
        order_request_ttl_ms,
        ..Default::default()
    };

    let result = config.validate();

    if is_valid {
        assert_eq!(result, Ok(()));
    } else {
        let ConfigError::Range { field, .. } =
            result.expect_err("out-of-range TTL must fail validation")
        else {
            panic!("Expected a range error")
        };

        assert_eq!(field, "order_request_ttl_ms");
    }
}

#[rstest]
#[case(None)]
#[case(Some(vec![]))]
fn test_config_requires_option_families(#[case] instrument_families: Option<Vec<String>>) {
    let data = OKXDataClientConfig {
        instrument_types: vec![OKXInstrumentType::Option],
        instrument_families: instrument_families.clone(),
        ..Default::default()
    };

    let execution = OKXExecutionClientConfig {
        instrument_types: vec![OKXInstrumentType::Option],
        instrument_families,
        ..Default::default()
    };

    let expected = Err(ConfigError::dependency(
        "instrument_types",
        "instrument_families",
        "OPTION requires at least one family",
    ));
    assert_eq!(data.validate(), expected);
    assert_eq!(execution.validate(), expected);
}

#[rstest]
#[case(OKXInstrumentType::Swap)]
#[case(OKXInstrumentType::Futures)]
#[case(OKXInstrumentType::Option)]
fn test_config_rejects_mixed_event_family_namespace(#[case] derivative: OKXInstrumentType) {
    let data = OKXDataClientConfig {
        instrument_types: vec![derivative, OKXInstrumentType::Events],
        instrument_families: Some(vec!["BTC-USD".to_string()]),
        ..Default::default()
    };

    let execution = OKXExecutionClientConfig {
        instrument_types: data.instrument_types.clone(),
        instrument_families: data.instrument_families.clone(),
        ..Default::default()
    };

    let expected = Err(ConfigError::invalid_value(
        "instrument_families",
        "EVENTS series and derivative families require separate clients",
    ));
    assert_eq!(data.validate(), expected);
    assert_eq!(
        execution.validate(),
        Err(ConfigError::unsupported_value(
            "instrument_types",
            EVENTS_EXECUTION_ERROR,
        ))
    );
}

#[rstest]
#[case::public(false)]
#[case::authenticated(true)]
fn test_http_constructor_preserves_config_error(#[case] authenticated: bool) {
    let result = if authenticated {
        OKXHttpClient::with_credentials(
            None,
            None,
            None,
            None,
            60,
            0,
            0,
            1_000,
            OKXEnvironment::Demo,
            None,
        )
    } else {
        OKXHttpClient::new(None, 60, 0, 0, 1_000, OKXEnvironment::Demo, None)
    };

    let error =
        result.expect_err("invalid retries must fail before credentials or transport setup");
    assert_eq!(
        error.downcast_ref::<ConfigError>(),
        Some(&ConfigError::range(
            "retry_delay_initial_ms",
            "must be positive"
        ))
    );
}

#[rstest]
#[case::public(false)]
#[case::authenticated(true)]
fn test_raw_http_constructor_preserves_config_error(#[case] authenticated: bool) {
    let result = if authenticated {
        OKXRawHttpClient::with_credentials(
            "key".into(),
            "secret".into(),
            "passphrase".into(),
            "http://127.0.0.1:1".into(),
            60,
            0,
            0,
            1_000,
            OKXEnvironment::Demo,
            None,
        )
    } else {
        OKXRawHttpClient::new(None, 60, 0, 0, 1_000, OKXEnvironment::Demo, None)
    };

    let error = result.expect_err("invalid retries must fail before transport setup");
    assert_eq!(
        error.downcast_ref::<ConfigError>(),
        Some(&ConfigError::range(
            "retry_delay_initial_ms",
            "must be positive"
        ))
    );
}

#[rstest]
fn test_execution_config_rejects_mmp_only_mass_cancel() {
    let config = OKXExecutionClientConfig {
        use_mm_mass_cancel: true,
        ..Default::default()
    };

    assert_eq!(
        config.validate(),
        Err(ConfigError::unsupported_value(
            "use_mm_mass_cancel",
            "MMP-only family cancellation does not cancel ordinary orders"
        ))
    );
}

#[rstest]
#[case::use_spot_margin(true, vec![OKXInstrumentType::Spot])]
#[case::margin_instrument_type(false, vec![OKXInstrumentType::Margin])]
fn test_execution_config_accepts_spot_position_reports_with_spot_margin(
    #[case] use_spot_margin: bool,
    #[case] instrument_types: Vec<OKXInstrumentType>,
) {
    let config = OKXExecutionClientConfig {
        use_spot_position_reports: true,
        use_spot_margin,
        instrument_types,
        ..Default::default()
    };

    assert_eq!(config.validate(), Ok(()));
}

#[rstest]
#[case::empty("", true, false)]
#[case::whitespace("  ", true, false)]
#[case::padded(" USDT", true, false)]
#[case::lowercase("usdt", true, false)]
#[case::uppercase("USDC", true, true)]
#[case::disabled("", false, true)]
fn test_execution_config_validates_spot_positions_quote_currency(
    #[case] quote_currency: &str,
    #[case] use_spot_position_reports: bool,
    #[case] valid: bool,
) {
    let config = OKXExecutionClientConfig {
        use_spot_position_reports,
        spot_positions_quote_currency: quote_currency.to_string(),
        ..Default::default()
    };

    let expected = if valid {
        Ok(())
    } else {
        Err(ConfigError::invalid_value(
            "spot_positions_quote_currency",
            "must be an uppercase currency code such as USDT",
        ))
    };

    assert_eq!(config.validate(), expected);
}
