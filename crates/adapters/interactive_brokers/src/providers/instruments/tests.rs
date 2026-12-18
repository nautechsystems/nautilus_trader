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

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use nautilus_common::config::ConfigError;
use nautilus_core::{Params, UnixNanos};
use nautilus_model::{
    identifiers::{Symbol, Venue},
    instruments::CurrencyPair,
    types::{Price, Quantity, currency::Currency},
};
use rstest::rstest;

use super::*;

pub(super) fn contract_details_row(
    details: ibapi::contracts::ContractDetails,
) -> ContractDetailsWithLastTrade {
    ContractDetailsWithLastTrade {
        details,
        last_trade: None,
    }
}

impl InteractiveBrokersInstrumentProvider {
    pub(crate) fn insert_test_instrument(
        &self,
        instrument: InstrumentAny,
        contract_id: i32,
        price_magnifier: i32,
    ) {
        let instrument_id = instrument.id();
        self.instruments.insert(instrument_id, instrument);
        self.contract_id_to_instrument_id
            .insert(contract_id, instrument_id);
        self.contracts.insert(
            instrument_id,
            Contract {
                contract_id,
                security_type: Some(SecurityType::Stock),
                ..Default::default()
            },
        );

        self.price_magnifiers.insert(instrument_id, price_magnifier);
    }

    pub(crate) fn insert_test_contract(&self, instrument_id: InstrumentId, contract: Contract) {
        self.contracts.insert(instrument_id, contract);
    }

    pub(crate) fn insert_test_contract_details(
        &self,
        instrument_id: InstrumentId,
        details: ibapi::contracts::ContractDetails,
    ) {
        self.contract_details
            .insert(instrument_id, contract_details_row(details));
    }

    pub(crate) fn insert_test_contract_id_mapping(
        &self,
        contract_id: i32,
        instrument_id: InstrumentId,
    ) {
        self.contract_id_to_instrument_id
            .insert(contract_id, instrument_id);
    }

    // Records the outcome of a contract ID lookup as `load_reported_contracts` would
    pub(crate) fn insert_test_contract_lookup(
        &self,
        contract_id: i32,
        instrument_id: Option<InstrumentId>,
    ) {
        let mut lookups = self.lookups.lock();

        match instrument_id {
            Some(instrument_id) => {
                lookups.contracts.insert(
                    contract_id,
                    Arc::new(tokio::sync::OnceCell::new_with(Some(Some(instrument_id)))),
                );
            }
            None => {
                let link = lookups.link;
                lookups.contracts_failed.insert(
                    contract_id,
                    (
                        tokio::time::Instant::now() + Duration::from_secs(600),
                        true,
                        link,
                    ),
                );
            }
        }
    }
}

struct TestStartupLoader {
    id_calls: AtomicUsize,
    contract_calls: AtomicUsize,
    fail_next_id: AtomicBool,
    resolve_ids: AtomicBool,
    resolve_contracts: AtomicBool,
    yield_on_load: bool,
}

impl TestStartupLoader {
    fn new(resolve_ids: bool, resolve_contracts: bool) -> Self {
        Self {
            id_calls: AtomicUsize::new(0),
            contract_calls: AtomicUsize::new(0),
            fail_next_id: AtomicBool::new(false),
            resolve_ids: AtomicBool::new(resolve_ids),
            resolve_contracts: AtomicBool::new(resolve_contracts),
            yield_on_load: false,
        }
    }
}

impl StartupInstrumentLoader for TestStartupLoader {
    async fn load_instrument_id(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<Option<InstrumentId>> {
        self.id_calls.fetch_add(1, Ordering::SeqCst);

        if self.yield_on_load {
            tokio::task::yield_now().await;
        }

        if self.fail_next_id.swap(false, Ordering::SeqCst) {
            anyhow::bail!("Socket disconnected");
        }

        Ok(self
            .resolve_ids
            .load(Ordering::SeqCst)
            .then_some(instrument_id))
    }

    async fn load_contract(
        &self,
        _configured: &ConfiguredContract,
    ) -> anyhow::Result<Vec<InstrumentId>> {
        self.contract_calls.fetch_add(1, Ordering::SeqCst);

        if self.yield_on_load {
            tokio::task::yield_now().await;
        }

        Ok(if self.resolve_contracts.load(Ordering::SeqCst) {
            vec![InstrumentId::new(
                Symbol::from("MSFT"),
                Venue::from("NASDAQ"),
            )]
        } else {
            Vec::new()
        })
    }
}

pub(super) fn create_test_instrument(instrument_id: InstrumentId) -> InstrumentAny {
    create_test_instrument_with_info(instrument_id, None)
}

pub(super) fn create_test_instrument_with_info(
    instrument_id: InstrumentId,
    info: Option<Params>,
) -> InstrumentAny {
    CurrencyPair::builder()
        .instrument_id(instrument_id)
        .raw_symbol(Symbol::from("EUR/USD"))
        .base_currency(Currency::from("EUR"))
        .quote_currency(Currency::from("USD"))
        .price_precision(4)
        .size_precision(0)
        .price_increment(Price::from("0.0001"))
        .size_increment(Quantity::from(1))
        .maybe_info(info)
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap()
        .into()
}

#[tokio::test]
async fn test_initialize_loads_all_configured_inputs_once() {
    let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("NASDAQ"));

    let contract_spec = Contract {
        security_type: Some(SecurityType::Stock),
        symbol: ibapi::contracts::Symbol::from("MSFT"),
        exchange: Exchange::from("NASDAQ"),
        ..Default::default()
    };

    let config = InteractiveBrokersInstrumentProviderConfig {
        load_ids: [instrument_id].into_iter().collect(),
        load_contracts: vec![ConfiguredContract::from(contract_spec)],
        ..Default::default()
    };

    let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();
    let loader = TestStartupLoader::new(true, true);

    let loaded_ids = provider.initialize_with_loader(&loader).await.unwrap();
    let second_result = provider.initialize_with_loader(&loader).await.unwrap();

    assert_eq!(
        loaded_ids,
        vec![
            instrument_id,
            InstrumentId::new(Symbol::from("MSFT"), Venue::from("NASDAQ")),
        ]
    );
    assert!(second_result.is_empty());
    assert_eq!(loader.id_calls.load(Ordering::SeqCst), 1);
    assert_eq!(loader.contract_calls.load(Ordering::SeqCst), 1);
    assert!(*provider.startup_initialized.lock().await);
}

#[tokio::test]
async fn test_initialize_fails_closed_and_retries_unresolved_input() {
    let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("NASDAQ"));

    let contract_spec = Contract {
        security_type: Some(SecurityType::Stock),
        symbol: ibapi::contracts::Symbol::from("MSFT"),
        exchange: Exchange::from("NASDAQ"),
        ..Default::default()
    };

    let config = InteractiveBrokersInstrumentProviderConfig {
        load_ids: [instrument_id].into_iter().collect(),
        load_contracts: vec![ConfiguredContract::from(contract_spec)],
        ..Default::default()
    };

    let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();
    let loader = TestStartupLoader::new(true, false);

    let error = provider.initialize_with_loader(&loader).await.unwrap_err();

    assert!(error.to_string().contains("contract at index 0"));
    assert!(!*provider.startup_initialized.lock().await);

    loader.resolve_contracts.store(true, Ordering::SeqCst);
    provider.initialize_with_loader(&loader).await.unwrap();

    assert_eq!(loader.id_calls.load(Ordering::SeqCst), 2);
    assert_eq!(loader.contract_calls.load(Ordering::SeqCst), 2);
    assert!(*provider.startup_initialized.lock().await);
}

#[tokio::test]
async fn test_initialize_preserves_load_error_and_allows_retry() {
    let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("NASDAQ"));

    let config = InteractiveBrokersInstrumentProviderConfig {
        load_ids: [instrument_id].into_iter().collect(),
        ..Default::default()
    };

    let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();
    let loader = TestStartupLoader::new(true, true);
    loader.fail_next_id.store(true, Ordering::SeqCst);

    let error = provider.initialize_with_loader(&loader).await.unwrap_err();

    let error_chain = format!("{error:#}");
    assert!(error_chain.contains("Failed to load configured IB instrument ID AAPL.NASDAQ"));
    assert!(error_chain.contains("Socket disconnected"));
    assert!(!*provider.startup_initialized.lock().await);

    provider.initialize_with_loader(&loader).await.unwrap();

    assert_eq!(loader.id_calls.load(Ordering::SeqCst), 2);
    assert!(*provider.startup_initialized.lock().await);
}

#[tokio::test]
async fn test_initialize_serializes_concurrent_calls() {
    let instrument_id = InstrumentId::new(Symbol::from("AAPL"), Venue::from("NASDAQ"));

    let config = InteractiveBrokersInstrumentProviderConfig {
        load_ids: [instrument_id].into_iter().collect(),
        ..Default::default()
    };

    let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();
    let mut loader = TestStartupLoader::new(true, true);
    loader.yield_on_load = true;

    let (first, second) = tokio::join!(
        provider.initialize_with_loader(&loader),
        provider.initialize_with_loader(&loader),
    );

    assert_eq!(first.unwrap().len() + second.unwrap().len(), 1);
    assert_eq!(loader.id_calls.load(Ordering::SeqCst), 1);
    assert!(*provider.startup_initialized.lock().await);
}

// TWS's placeholder contract ID for every SMART combo
pub(super) const SMART_BAG_CONTRACT_ID: i32 = 28_812_380;

pub(super) fn proto_varint(mut value: u64, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

pub(super) fn read_proto_varint(bytes: &[u8], pos: &mut usize) -> u64 {
    let mut value = 0;
    let mut shift = 0;

    loop {
        let byte = bytes[*pos];
        *pos += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return value;
        }
        shift += 7;
    }
}

// Answers the handshake and each contract details request (209) with no details: only
// ContractDataEnd (252) under its request ID. Returns the contract of each request
pub(super) async fn serve_contract_details_without_details(
    listener: tokio::net::TcpListener,
    requests: usize,
) -> Vec<Vec<u8>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn read_frame(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
        let length = socket.read_u32().await.unwrap();
        let mut frame = vec![0; length as usize];
        socket.read_exact(&mut frame).await.unwrap();
        frame
    }

    let (mut socket, _) = listener.accept().await.unwrap();
    let mut magic = [0_u8; 4];
    socket.read_exact(&mut magic).await.unwrap();
    let _version = read_frame(&mut socket).await;
    let handshake = b"213\x0020260924 12:03:00 UTC\0";
    socket.write_u32(handshake.len() as u32).await.unwrap();
    socket.write_all(handshake).await.unwrap();

    // StartApi, answered with nextValidId 100 and managed account DU123
    let start_api = read_frame(&mut socket).await;
    assert_eq!(i32::from_be_bytes(start_api[..4].try_into().unwrap()), 271);
    socket
        .write_all(&[0, 0, 0, 6, 0, 0, 0, 209, 8, 100])
        .await
        .unwrap();
    socket
        .write_all(&[
            0, 0, 0, 11, 0, 0, 0, 215, 10, 5, b'D', b'U', b'1', b'2', b'3',
        ])
        .await
        .unwrap();

    let mut contracts = Vec::new();

    for _ in 0..requests {
        let frame = read_frame(&mut socket).await;
        assert_eq!(i32::from_be_bytes(frame[..4].try_into().unwrap()), 209);
        // ContractDataRequest: request ID (field 1), then the contract (field 2)
        let body = &frame[4..];
        let mut pos = 1;
        let request_id = read_proto_varint(body, &mut pos);
        assert_eq!(body[pos], 0x12);
        pos += 1;
        let length = read_proto_varint(body, &mut pos) as usize;
        contracts.push(body[pos..pos + length].to_vec());

        let mut end = vec![0x08];
        proto_varint(request_id, &mut end);
        let mut response = (end.len() as u32 + 4).to_be_bytes().to_vec();
        response.extend_from_slice(&252_u32.to_be_bytes());
        response.extend_from_slice(&end);
        socket.write_all(&response).await.unwrap();
    }

    let mut rest = Vec::new();
    socket.read_to_end(&mut rest).await.unwrap();
    contracts
}

pub(super) fn sub_dollar_stock_details() -> ibapi::contracts::ContractDetails {
    ibapi::contracts::ContractDetails {
        contract: Contract {
            contract_id: 575_890_378,
            symbol: ibapi::contracts::Symbol::from("SNDL"),
            security_type: Some(SecurityType::Stock),
            exchange: Exchange::from("SMART"),
            primary_exchange: Exchange::from("NASDAQ"),
            currency: ibapi::contracts::Currency::from("USD"),
            local_symbol: "SNDL".to_string(),
            ..Default::default()
        },
        min_tick: 0.0001,
        valid_exchanges: vec!["SMART".to_string(), "NASDAQ".to_string()],
        market_rule_ids: vec![557, 558],
        ..Default::default()
    }
}

#[rstest]
fn test_filter_sec_types_uses_typed_ib_codes() {
    let config = InteractiveBrokersInstrumentProviderConfig {
        filter_sec_types: [IbSecurityType::Option].into_iter().collect(),
        ..Default::default()
    };

    let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();

    assert!(provider.is_filtered_sec_type(&SecurityType::Option.to_string()));
    assert!(!provider.is_filtered_sec_type(&SecurityType::Stock.to_string()));
}

#[rstest]
fn price_magnifier_is_none_until_contract_metadata_is_loaded() {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let instrument_id = InstrumentId::from("ZCZ6.CBOT");
    provider
        .instruments
        .insert(instrument_id, create_test_instrument(instrument_id));

    assert_eq!(provider.price_magnifier(&instrument_id), None);
    assert_eq!(provider.get_price_magnifier(&instrument_id), 1);

    let details = ibapi::contracts::ContractDetails {
        price_magnifier: 100,
        ..Default::default()
    };
    provider
        .contract_details
        .insert(instrument_id, contract_details_row(details));

    assert_eq!(provider.price_magnifier(&instrument_id), Some(100));
    assert_eq!(provider.get_price_magnifier(&instrument_id), 100);
}

#[tokio::test]
async fn ensure_price_magnifier_skips_the_request_when_the_magnifier_is_known() {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let instrument_id = InstrumentId::from("ZCZ6.CBOT");
    provider.price_magnifiers.insert(instrument_id, 100);
    let requests = AtomicUsize::new(0);

    let magnifier = provider
        .ensure_price_magnifier_with(instrument_id, Duration::from_secs(5), || async {
            requests.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .await
        .unwrap();

    assert_eq!(magnifier, 100);
    assert_eq!(requests.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn ensure_price_magnifier_takes_it_from_requested_contract_details() {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let instrument_id = InstrumentId::from("ZCZ6.CBOT");

    let magnifier = provider
        .ensure_price_magnifier_with(instrument_id, Duration::from_secs(5), || async {
            let details = ibapi::contracts::ContractDetails {
                price_magnifier: 100,
                ..Default::default()
            };
            provider
                .contract_details
                .insert(instrument_id, contract_details_row(details));
            Ok(())
        })
        .await
        .unwrap();

    assert_eq!(magnifier, 100);
}

#[rstest]
#[case::no_details(false, "IB price magnifier for ZCZ6.CBOT is unknown")]
#[case::request_failed(true, "Failed to load IB contract details for ZCZ6.CBOT")]
#[tokio::test]
async fn ensure_price_magnifier_fails_when_ib_supplies_none(
    #[case] request_fails: bool,
    #[case] expected: &str,
) {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let instrument_id = InstrumentId::from("ZCZ6.CBOT");

    let error = provider
        .ensure_price_magnifier_with(instrument_id, Duration::from_secs(5), || async {
            if request_fails {
                anyhow::bail!("Socket disconnected");
            }
            Ok(())
        })
        .await
        .unwrap_err();

    assert!(format!("{error:#}").starts_with(expected), "{error:#}");
    assert_eq!(provider.price_magnifier(&instrument_id), None);
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn ensure_price_magnifier_times_out_when_the_request_never_completes() {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let instrument_id = InstrumentId::from("ZCZ6.CBOT");
    let timeout = Duration::from_secs(5);
    let start = tokio::time::Instant::now();

    let error = provider
        .ensure_price_magnifier_with(instrument_id, timeout, std::future::pending)
        .await
        .unwrap_err();

    assert_eq!(
        format!("{error:#}"),
        "Timed out after 5s loading IB contract details for ZCZ6.CBOT"
    );
    assert_eq!(tokio::time::Instant::now() - start, timeout);
    assert_eq!(provider.price_magnifier(&instrument_id), None);
}

#[rstest]
fn test_provider_rejects_duplicate_contracts_before_loading() {
    let config = serde_json::from_value(serde_json::json!({
        "load_contracts": [{"conId": 265_598}, {"conId": 265_598}]
    }))
    .unwrap();
    let error = InteractiveBrokersInstrumentProvider::new(config).unwrap_err();

    assert_eq!(error, ConfigError::duplicate("load_contracts", None));
}

fn create_test_provider_with_cache() -> (InteractiveBrokersInstrumentProvider, tempfile::TempDir) {
    let temp_dir = tempfile::TempDir::new().unwrap();
    let cache_path = temp_dir
        .path()
        .join("test_cache.json")
        .to_str()
        .unwrap()
        .to_string();

    let config = InteractiveBrokersInstrumentProviderConfig::builder()
        .cache_path(cache_path)
        .cache_validity_days(7_u32)
        .build();

    let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();
    (provider, temp_dir)
}

fn opra_option_contract_details(mut contract: Contract) -> ibapi::contracts::ContractDetails {
    contract.contract_id = 12_345;
    contract.symbol = ibapi::contracts::Symbol::from("AAPL");
    contract.security_type = Some(SecurityType::Option);
    contract.exchange = Exchange::from("SMART");
    contract.currency = ibapi::contracts::Currency::from("USD");
    contract.local_symbol = "AAPL  270115P00155000".to_string();
    contract.last_trade_date_or_contract_month = Some("20270115".parse().unwrap());
    contract.strike = Some(155.0);
    contract.right = Some(ibapi::contracts::OptionRight::Put);
    contract.multiplier = Some(100.0);

    ibapi::contracts::ContractDetails {
        contract,
        min_tick: 0.01,
        underlying_symbol: "AAPL".to_string(),
        underlying_security_type: Some(SecurityType::Stock),
        valid_exchanges: vec!["SMART".to_string(), "CBOE".to_string()],
        ..Default::default()
    }
}

fn cached_option_underlying(provider: &InteractiveBrokersInstrumentProvider) -> Contract {
    let instrument = nautilus_model::instruments::stubs::equity_aapl();
    let mut underlying = Contract::stock("AAPL").build();
    underlying.contract_id = 265_598;
    provider.cache_instrument(
        instrument.id,
        instrument.into(),
        None,
        Some(underlying.clone()),
        None,
        false,
    );
    underlying
}

fn option_chain_exchanges() -> Vec<crate::stubs::IbExchange> {
    serde_json::from_str(include_str!(
        "../../../test_data/option_chain_responses.json"
    ))
    .unwrap()
}

// Advertises a single expiry, so a chain build asks for one set of rows
fn constructed_option_chain_exchanges() -> Vec<crate::stubs::IbExchange> {
    serde_json::from_str(include_str!(
        "../../../test_data/option_chain_responses_constructed.json"
    ))
    .unwrap()
}

#[tokio::test]
async fn test_refresh_instruments_persists_fresh_definitions_and_reports_missing_ids() {
    let (provider, _dir) = create_test_provider_with_cache();
    let wanted = InstrumentId::from("AAPL  270115P00155000.OPRA");
    let missing = InstrumentId::from("AAPL  270115P00156000.OPRA");
    provider.insert_test_instrument(create_test_instrument(wanted), 730_296_514, 1);
    provider.insert_test_instrument(create_test_instrument(missing), 12_346, 1);

    let mut exchanges = option_chain_exchanges();
    exchanges.remove(1);
    let empty_end = exchanges[1].responses[1].clone();
    for frame in &mut exchanges[1].responses {
        frame[9] -= 1;
    }
    exchanges.push(crate::stubs::IbExchange {
        request: 209,
        request_body: None,
        responses: vec![empty_end.clone()],
    });
    let mut fallback_end = empty_end;
    fallback_end[9] += 1;
    exchanges.push(crate::stubs::IbExchange {
        request: 209,
        request_body: None,
        responses: vec![fallback_end],
    });

    crate::stubs::with_ib_replay(exchanges, async |client| {
        let load = provider
            .refresh_instruments(
                &client,
                &provider,
                Some(wanted.venue),
                Duration::from_secs(5),
            )
            .await;
        assert_eq!(load.instrument_ids, [wanted]);
        assert_eq!(load.failures.len(), 1);
        assert!(
            load.failures[0].contains(missing.to_string().as_str()),
            "{load:?}"
        );
        let reloaded = InteractiveBrokersInstrumentProvider::new(provider.config.clone()).unwrap();
        assert!(
            reloaded
                .load_cache(provider.config.cache_path.as_deref().unwrap())
                .await
                .unwrap()
        );
        assert!(matches!(
            reloaded.find(&wanted),
            Some(InstrumentAny::OptionContract(_))
        ));
    })
    .await;
}

#[rstest]
#[case::spec(false)]
#[case::instrument_id(true)]
#[tokio::test]
async fn test_contract_request_keeps_definition_before_decode_error(#[case] by_id: bool) {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let mut exchanges = option_chain_exchanges();
    exchanges.remove(1);

    // The contract lookup is now the first request after the handshake
    for frame in &mut exchanges[1].responses {
        frame[9] -= 1;
    }
    exchanges[1].responses[1][4..8].copy_from_slice(&210_i32.to_be_bytes());

    crate::stubs::with_ib_replay(exchanges, async |client| {
        let contract =
            parse_contract_with_legs(&serde_json::json!({ "conId": 730_296_514 })).unwrap();
        let id = if by_id {
            InstrumentId::from("AAPL  270115P00155000.CBOE")
        } else {
            InstrumentId::from("AAPL  270115P00155000.OPRA")
        };
        provider.insert_test_instrument(create_test_instrument(id), 730_296_514, 1);
        let load = if by_id {
            let filters = HashMap::from([("exchange".into(), "SMART".into())]);
            provider
                .load_instrument_with_failures(
                    &client,
                    id,
                    Some(&provider),
                    Some(filters),
                    Duration::from_secs(5),
                )
                .await
        } else {
            provider
                .load_contract_spec_with_failures(
                    &client,
                    &contract,
                    None,
                    true,
                    Duration::from_secs(5),
                )
                .await
        }
        .expect("retain the decoded definition");
        assert_eq!(load.instrument_ids, [id]);
        assert!(!load.failures.is_empty());
        assert!(matches!(
            provider.find(&id),
            Some(InstrumentAny::OptionContract(_))
        ));
    })
    .await;
}

#[rstest]
#[case::minimum(Some(100), None)]
#[case::maximum(None, Some(0))]
#[tokio::test]
async fn test_contract_request_overrides_default_option_expiry_days(
    #[case] min_expiry_days: Option<u32>,
    #[case] max_expiry_days: Option<u32>,
) {
    let config = InteractiveBrokersInstrumentProviderConfig {
        min_expiry_days,
        max_expiry_days,
        ..Default::default()
    };
    let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();
    let underlying = cached_option_underlying(&provider);
    let mut exchanges = constructed_option_chain_exchanges();
    let expiry = expiry_bound_from_days(Some(7)).unwrap();

    // Move both the advertised expiry and its contract row to next week
    for exchange in &mut exchanges[1..] {
        let frame = &mut exchange.responses[0];
        let offset = frame
            .windows(8)
            .position(|bytes| bytes == b"20270115")
            .unwrap();
        frame[offset..offset + 8].copy_from_slice(expiry.as_bytes());
    }
    let row = &mut exchanges[2].responses[0];
    let offset = row
        .windows(7)
        .position(|bytes| bytes == b"270115P")
        .unwrap();
    row[offset..offset + 6].copy_from_slice(&expiry.as_bytes()[2..]);

    crate::stubs::with_ib_replay(exchanges, async |client| {
        let spec = serde_json::json!({
            "build_options_chain": true, "min_expiry_days": 0, "max_expiry_days": u32::MAX
        });
        let load = provider
            .load_contract_spec_with_failures(
                &client,
                &underlying,
                Some(&spec),
                false,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        let id = provider
            .get_instrument_id_by_contract_id(12_345)
            .expect("option expiring next week");
        assert!(load.instrument_ids.contains(&id), "{load:?}");
        assert!(load.failures.is_empty(), "{load:?}");
    })
    .await;
}

#[rstest]
#[case::clean_cached_expiry(true, false, true, true)]
#[case::contract_id_only(false, true, true, true)]
#[case::expiry_fails_after_valid_row(false, false, true, false)]
#[case::empty_advertised_expiry(false, false, false, true)]
#[tokio::test]
async fn test_option_chain_returns_only_rows_for_requested_expiries(
    #[case] cached: bool,
    #[case] con_id_only: bool,
    #[case] has_row: bool,
    #[case] clean_end: bool,
) {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let mut underlying = cached_option_underlying(&provider);
    let mut option = opra_option_contract_details(Contract::default());

    if cached {
        provider
            .process_contract_detail(&contract_details_row(option.clone()), None, false)
            .unwrap();
    }

    // A second expiry for the same symbol and exchange is already in the cache
    option.contract.contract_id = 54_321;
    option.contract.local_symbol = "AAPL  270219P00155000".into();
    option.contract.last_trade_date_or_contract_month = Some("20270219".parse().unwrap());
    provider
        .process_contract_detail(&contract_details_row(option.clone()), None, false)
        .unwrap();

    if con_id_only {
        underlying = parse_contract_with_legs(&serde_json::json!({ "conId": 265_598 })).unwrap();
    }

    let mut exchanges = constructed_option_chain_exchanges();
    let responses = &mut exchanges[2].responses;

    if !clean_end {
        // ContractData with only the request ID is a malformed row
        responses[1][4..8].copy_from_slice(&210_i32.to_be_bytes());
    }

    if !has_row {
        responses.remove(0);
    }

    let load = crate::stubs::with_ib_replay(exchanges, async |client| {
        let spec = serde_json::json!({ "build_options_chain": true });
        provider
            .load_contract_spec_with_failures(
                &client,
                &underlying,
                Some(&spec),
                false,
                Duration::from_secs(5),
            )
            .await
            .unwrap()
    })
    .await;

    let current = InstrumentId::from("AAPL  270115P00155000.OPRA");
    let stale = InstrumentId::from("AAPL  270219P00155000.OPRA");
    assert!(
        load.instrument_ids
            .contains(&InstrumentId::from("AAPL.XNAS"))
    );
    assert_eq!(load.instrument_ids.contains(&current), has_row, "{load:?}");
    assert!(!load.instrument_ids.contains(&stale), "{load:?}");
    assert_eq!(load.failures.is_empty(), clean_end && has_row, "{load:?}");
    if has_row {
        let contract = provider.instrument_id_to_ib_contract(&current).unwrap();
        assert_eq!(
            expiry_text(&contract.last_trade_date_or_contract_month),
            "20270115"
        );
    }
}

#[rstest]
#[case::typed(Some("FUT"), "dated_future_by_id")]
#[case::untyped(None, "future_by_id")]
#[tokio::test]
async fn test_futures_chain_qualifies_contract_id_before_expanding(
    #[case] sec_type: Option<&str>,
    #[case] scenario: &str,
) {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let mut exchanges: Vec<crate::stubs::IbExchange> = serde_json::from_str(include_str!(
        "../../../test_data/futures_option_chain_responses.json"
    ))
    .unwrap();
    exchanges.truncate(3);
    exchanges[1].responses = exchanges[2].responses.clone();
    for row in &mut exchanges[1].responses {
        row[9] -= 1;
    }
    crate::stubs::check_ib_request_bodies(&mut exchanges, scenario);
    let mut spec = serde_json::json!({"conId": 649_180_684, "build_futures_chain": true});
    if let Some(value) = sec_type {
        spec["secType"] = value.into();
    }
    crate::stubs::with_ib_replay(exchanges, async |client| {
        let contract = crate::common::contracts::parse_requested_contract(&spec).unwrap();
        let load = provider
            .load_contract_spec_with_failures(
                &client,
                &contract,
                Some(&spec),
                false,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert!(load.failures.is_empty(), "{load:?}");
        assert_eq!(load.instrument_ids.len(), 1);
        assert_eq!(
            provider.get_instrument_id_by_contract_id(649_180_684),
            Some(load.instrument_ids[0])
        );
    })
    .await;
}

#[tokio::test]
async fn test_contract_request_checks_explicit_option_selectors_before_using_cached_stock() {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    cached_option_underlying(&provider);
    let mut exchanges = option_chain_exchanges();
    exchanges.remove(1);
    exchanges[1].responses.remove(0);
    exchanges[1].responses[0][9] -= 1;
    crate::stubs::check_ib_request_bodies(&mut exchanges, "cached_stock_requested_as_option");
    crate::stubs::with_ib_replay(exchanges, async |client| {
        let spec = serde_json::json!({"conId": 265_598, "secType": "OPT", "right": "P"});
        let contract = crate::common::contracts::parse_requested_contract(&spec).unwrap();
        let load = provider
            .load_contract_spec_with_failures(
                &client,
                &contract,
                Some(&spec),
                false,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert!(load.instrument_ids.is_empty(), "{load:?}");
    })
    .await;
}

#[rstest]
#[case::expired(-1, 0, 0, false)]
#[case::today(0, 0, 0, true)]
#[case::tomorrow(1, 1, 1, true)]
#[case::after_max(2, 0, 1, false)]
#[tokio::test]
async fn test_futures_chain_applies_calendar_expiry_dates(
    #[case] days: i64,
    #[case] min: u32,
    #[case] max: u32,
    #[case] expected: bool,
) {
    let mut exchanges: Vec<crate::stubs::IbExchange> = serde_json::from_str(include_str!(
        "../../../test_data/futures_option_chain_responses.json"
    ))
    .unwrap();
    exchanges.truncate(3);
    exchanges.remove(1);
    let expiry = Offset::UTC
        .to_datetime(Timestamp::now())
        .date()
        .checked_add(jiff::Span::new().days(days))
        .unwrap()
        .strftime("%Y%m%d")
        .to_string();
    let row = &mut exchanges[1].responses[0];
    let index = row
        .windows(8)
        .position(|bytes| bytes == b"20270319")
        .unwrap();
    row[index..index + 8].copy_from_slice(expiry.as_bytes());
    for row in &mut exchanges[1].responses {
        row[9] -= 1;
    }
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    crate::stubs::with_ib_replay(exchanges, async |client| {
        let count = provider
            .fetch_futures_chain(
                &client,
                "ES",
                "CME",
                "USD",
                Some("ES"),
                true,
                Some(min),
                Some(max),
            )
            .await
            .unwrap();
        assert_eq!(count, usize::from(expected));
    })
    .await;
}

#[rstest]
#[case::complete(None)]
#[case::partial_underlying_scan(Some(2))]
#[case::partial_qualification(Some(1))]
#[tokio::test]
async fn test_option_chain_uses_only_observed_futures(#[case] partial_request: Option<usize>) {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let stale = ibapi::contracts::ContractDetails {
        contract: Contract {
            contract_id: 503,
            symbol: ibapi::contracts::Symbol::from("ES"),
            security_type: Some(SecurityType::Future),
            exchange: Exchange::from("CME"),
            local_symbol: "ESZ7".into(),
            last_trade_date_or_contract_month: Some("20271217".parse().unwrap()),
            ..Default::default()
        },
        min_tick: 0.25,
        underlying_symbol: "ES".into(),
        ..Default::default()
    };
    let stale_id = provider
        .process_contract_detail(&contract_details_row(stale.clone()), None, false)
        .unwrap()
        .unwrap();
    let mut exchanges: Vec<crate::stubs::IbExchange> = serde_json::from_str(include_str!(
        "../../../test_data/futures_option_chain_responses_constructed.json"
    ))
    .unwrap();

    exchanges.remove(3);
    for exchange in &mut exchanges[3..] {
        for frame in &mut exchange.responses {
            frame[9] -= 1;
        }
    }

    if let Some(index) = partial_request {
        // An undecodable ContractData follows the usable row on the selected request
        exchanges[index].responses[1][4..8].copy_from_slice(&210_i32.to_be_bytes());
    }
    crate::stubs::with_ib_replay(exchanges, async |client| {
        let spec = serde_json::json!({
            "conId": 500, "secType": "CONTFUT", "build_futures_chain": true, "build_options_chain": true
        });
        let contract = parse_contract_with_legs(&spec).unwrap();
        let load = provider.load_contract_spec_with_failures(&client, &contract, Some(&spec), false, Duration::from_secs(5)).await.unwrap();

        let future = provider.get_instrument_id_by_contract_id(501).unwrap();
        assert!(load.instrument_ids.contains(&future), "{load:?}");
        assert!(!load.instrument_ids.contains(&stale_id), "{load:?}");
        assert_eq!(load.failures.is_empty(), partial_request.is_none(), "{load:?}");
        assert!(provider.get_instrument_id_by_contract_id(502).is_some_and(|id| load.instrument_ids.contains(&id)), "{load:?}");
    }).await;
}

#[rstest]
#[case::empty_qualification(649_180_684, false)]
#[case::mismatched_contract_id(999, true)]
#[tokio::test]
async fn test_option_chain_requires_qualified_continuous_future(
    #[case] requested_id: i32,
    #[case] has_qualification_row: bool,
) {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let mut exchanges: Vec<crate::stubs::IbExchange> = serde_json::from_str(include_str!(
        "../../../test_data/futures_option_chain_responses.json"
    ))
    .unwrap();
    exchanges.truncate(2);
    if !has_qualification_row {
        exchanges[1].responses.remove(0);
    }

    crate::stubs::with_ib_replay(exchanges, async |client| {
        let spec = serde_json::json!({
            "conId": requested_id, "secType": "CONTFUT", "symbol": "ES", "exchange": "CME", "build_options_chain": true
        });
        let contract = parse_contract_with_legs(&spec).unwrap();
        let result = provider.load_contract_spec_with_failures(&client, &contract, Some(&spec), false, Duration::from_secs(5)).await;
        let load = result.unwrap();
        assert!(load.instrument_ids.is_empty());
        assert!(load.failures.iter().any(|failure| failure.contains(&requested_id.to_string())), "{load:?}");
        assert_eq!(provider.count(), 0);
    }).await;
}

#[tokio::test]
async fn test_option_chain_setup_failure_keeps_startup_retryable() {
    let config = InteractiveBrokersInstrumentProviderConfig::builder()
        .load_contracts(vec![ConfiguredContract::from(Contract {
            contract_id: 265_598,
            ..Contract::stock("AAPL").build()
        })])
        .build_options_chain(true)
        .build();
    let provider = InteractiveBrokersInstrumentProvider::new(config).unwrap();
    let underlying = cached_option_underlying(&provider);
    let mut exchanges = option_chain_exchanges();
    exchanges.truncate(1);
    crate::stubs::with_ib_replay(exchanges, async |client| {
        client.disconnect().await;
        let result = provider.initialize_with_client(&client).await;
        assert!(result.is_err(), "{result:?}");
        assert!(!*provider.startup_initialized.lock().await);

        let load = provider
            .load_contract_spec_with_failures(
                &client,
                &underlying,
                None,
                false,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(load.instrument_ids, [InstrumentId::from("AAPL.XNAS")]);
        assert!(!load.failures.is_empty());
    })
    .await;
}

#[rstest]
#[case::zero_price_increment("IBM", "NASDAQ", 0.0, "USD", "price_increment")]
#[case::unknown_currency("IBM", "NASDAQ", 0.01, "UNKNOWN", "UNKNOWN")]
#[case::missing_stock_symbol("", "NASDAQ", 0.01, "USD", "symbol")]
#[case::missing_exchange("IBM", "", 0.01, "USD", "Invalid IB contract venue")]
fn test_contract_rows_keep_equities_around_an_invalid_definition(
    #[case] symbol: &str,
    #[case] exchange: &str,
    #[case] min_tick: f64,
    #[case] currency: &str,
    #[case] reason: &str,
) {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let mut load = ContractSpecLoad::default();

    let rows = [
        ("AAPL", "NASDAQ", 101, 0.01, "USD"),
        (symbol, exchange, 102, min_tick, currency),
        ("MSFT", "NASDAQ", 103, 0.01, "USD"),
    ]
    .map(|(symbol, exchange, contract_id, min_tick, currency)| {
        ibapi::contracts::ContractDetails {
            contract: Contract {
                contract_id,
                currency: ibapi::contracts::Currency::from(currency),
                local_symbol: symbol.to_string(),
                exchange: Exchange::from(exchange),
                primary_exchange: Exchange::from(""),
                ..Contract::stock(symbol).build()
            },
            min_tick,
            ..Default::default()
        }
    });

    provider.process_observed_contracts(
        rows.map(contract_details_row).into(),
        None,
        false,
        &mut load,
    );

    assert_eq!(
        load.instrument_ids,
        [
            InstrumentId::from("AAPL.XNAS"),
            InstrumentId::from("MSFT.XNAS")
        ]
    );
    assert_eq!(load.failures.len(), 1);
    assert!(
        load.failures[0].contains("con_id=102") && load.failures[0].contains(reason),
        "{:?}",
        load.failures
    );
    assert_eq!(provider.count(), 2);
    assert!(provider.get_instrument_id_by_contract_id(102).is_none());
}

#[rstest]
fn test_process_contract_detail_fails_a_contract_that_does_not_parse() {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let mut details = opra_option_contract_details(Contract::default());
    details.contract.last_trade_date_or_contract_month = None;

    let result = provider.process_contract_detail(
        &contract_details_row(details),
        Some(Venue::from("OPRA")),
        false,
    );

    assert!(result.is_err(), "{result:?}");
    assert_eq!(provider.count(), 0);
}

#[rstest]
#[case::eastern(Some("US/Eastern"), "USD", true)]
#[case::central(Some("US/Central"), "USD", true)]
#[case::new_york(Some("America/New_York"), "USD", true)]
#[case::legacy(Some("EST (Eastern Standard Time)"), "USD", true)]
#[case::london(Some("GB-Eire"), "GBP", false)]
#[case::london_quoted_in_usd(Some("GB-Eire"), "USD", false)]
#[case::hong_kong(Some("Hongkong"), "HKD", false)]
// Without a time zone the currency decides
#[case::no_zone_usd(Some(""), "USD", true)]
#[case::no_zone_gbp(Some(""), "GBP", false)]
#[case::no_details_usd(None, "USD", true)]
#[case::no_details_hkd(None, "HKD", false)]
fn test_lists_in_us(
    #[case] time_zone_id: Option<&str>,
    #[case] currency: &str,
    #[case] expected: bool,
) {
    let provider = InteractiveBrokersInstrumentProvider::new(
        InteractiveBrokersInstrumentProviderConfig::default(),
    )
    .unwrap();
    let mut equity = nautilus_model::instruments::stubs::equity_aapl();
    equity.currency = Currency::from(currency);
    let instrument_id = equity.id;
    provider.insert_test_instrument(equity.into(), 265_598, 1);

    if let Some(time_zone_id) = time_zone_id {
        provider.insert_test_contract_details(
            instrument_id,
            ibapi::contracts::ContractDetails {
                time_zone_id: time_zone_id.to_string(),
                ..Default::default()
            },
        );
    }

    assert_eq!(provider.lists_in_us(&instrument_id), expected);
}
