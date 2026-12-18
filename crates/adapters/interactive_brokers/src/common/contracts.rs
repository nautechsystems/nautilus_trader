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

//! Contract parsing utilities for Interactive Brokers adapter.

use std::str::FromStr;

use anyhow::Context;
use ibapi::contracts::{
    ComboLeg, Contract, Currency as IBCurrency, Exchange as IBExchange, Expiry, LegAction,
    OptionRight, SecurityIdType, SecurityType, Symbol,
};
use indexmap::IndexMap;
use nautilus_core::Params;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::common::{
    enums::{IbOptionRight, IbSecurityType},
    symbology::expiry_text,
};

pub(crate) const KEY_BUILD_OPTIONS_CHAIN: &str = "build_options_chain";
pub(crate) const KEY_BUILD_FUTURES_CHAIN: &str = "build_futures_chain";
pub(crate) const KEY_MIN_EXPIRY_DAYS: &str = "min_expiry_days";
pub(crate) const KEY_MAX_EXPIRY_DAYS: &str = "max_expiry_days";
pub(crate) const KEY_OPTIONS_CHAIN_EXCHANGE: &str = "options_chain_exchange";
pub(crate) const KEY_OPTIONS_CHAIN_EXCHANGE_ALT: &str = "optionsChainExchange";

/// A configured IB contract with optional per-contract chain-building settings.
#[derive(Clone, Debug, PartialEq)]
pub struct ConfiguredContract {
    /// The IB contract to load.
    pub contract: Contract,
    /// Whether to build the options chain for this contract, overriding the global flag.
    pub build_options_chain: Option<bool>,
    /// Whether to build the futures chain for this contract, overriding the global flag.
    pub build_futures_chain: Option<bool>,
    /// Minimum expiry days for this contract's chains, overriding the global value.
    pub min_expiry_days: Option<u32>,
    /// Maximum expiry days for this contract's chains, overriding the global value.
    pub max_expiry_days: Option<u32>,
    /// Exchange override for options chain lookups.
    pub options_chain_exchange: Option<String>,
}

impl From<Contract> for ConfiguredContract {
    fn from(contract: Contract) -> Self {
        Self {
            contract,
            build_options_chain: None,
            build_futures_chain: None,
            min_expiry_days: None,
            max_expiry_days: None,
            options_chain_exchange: None,
        }
    }
}

impl ConfiguredContract {
    /// Convert to the JSON representation used in configuration files.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let mut json = contract_to_json_with_legs(&self.contract);

        if let Value::Object(map) = &mut json {
            for (key, value) in self.chain_entries() {
                map.insert(key.to_string(), value);
            }
        }

        json
    }

    /// Chain-building spec for `load_contract_spec`, when any per-contract setting is present.
    #[must_use]
    pub fn chain_spec_json(&self) -> Option<Value> {
        let entries = self.chain_entries();

        if entries.is_empty() {
            return None;
        }

        let mut map = serde_json::Map::new();
        for (key, value) in entries {
            map.insert(key.to_string(), value);
        }

        Some(Value::Object(map))
    }

    fn chain_entries(&self) -> Vec<(&'static str, Value)> {
        let mut entries = Vec::new();
        if let Some(value) = self.build_options_chain {
            entries.push((KEY_BUILD_OPTIONS_CHAIN, Value::from(value)));
        }

        if let Some(value) = self.build_futures_chain {
            entries.push((KEY_BUILD_FUTURES_CHAIN, Value::from(value)));
        }

        if let Some(value) = self.min_expiry_days {
            entries.push((KEY_MIN_EXPIRY_DAYS, Value::from(value)));
        }

        if let Some(value) = self.max_expiry_days {
            entries.push((KEY_MAX_EXPIRY_DAYS, Value::from(value)));
        }

        if let Some(value) = &self.options_chain_exchange {
            entries.push((KEY_OPTIONS_CHAIN_EXCHANGE, Value::from(value.as_str())));
        }

        entries
    }
}

/// Converts an IB contract into JSON metadata without `comboLegs` and `deltaNeutralContract`.
///
/// The metadata includes `comboLegsDescrip`. Instrument `info["contract"]` also carries `comboLegs`.
#[must_use]
pub fn contract_to_json_value(contract: &Contract) -> Value {
    serde_json::json!({
        "secType": contract.security_type.as_ref().map(security_type_to_code),
        "conId": contract.contract_id,
        "exchange": contract.exchange.to_string(),
        "primaryExchange": contract.primary_exchange.to_string(),
        "symbol": contract.symbol.to_string(),
        "localSymbol": contract.local_symbol,
        "currency": contract.currency.to_string(),
        "tradingClass": contract.trading_class,
        "lastTradeDateOrContractMonth": expiry_text(&contract.last_trade_date_or_contract_month),
        "multiplier": contract.multiplier.map_or_else(String::new, |multiplier| multiplier.to_string()),
        "strike": contract.strike.unwrap_or_default(),
        "right": contract.right,
        "includeExpired": contract.include_expired,
        "secIdType": contract.security_id_type,
        "secId": contract.security_id,
        "description": contract.description,
        "issuerId": contract.issuer_id,
        "comboLegsDescrip": contract.combo_legs_description,
    })
}

pub(crate) fn contract_to_json_with_legs(contract: &Contract) -> Value {
    let mut json = contract_to_json_value(contract);
    if !contract.combo_legs.is_empty() {
        let legs: Vec<_> = contract
            .combo_legs
            .iter()
            .map(ComboLegMetadata::from)
            .collect();
        json["comboLegs"] = serde_json::json!(legs);
    }

    json
}

#[derive(Deserialize, Serialize)]
struct ComboLegMetadata {
    #[serde(rename = "conId")]
    contract_id: i32,
    action: LegAction,
    ratio: i32,
    exchange: String,
}

impl From<&ComboLeg> for ComboLegMetadata {
    fn from(leg: &ComboLeg) -> Self {
        Self {
            contract_id: leg.contract_id,
            action: leg.action,
            ratio: leg.ratio,
            exchange: leg.exchange.clone(),
        }
    }
}

impl From<ComboLegMetadata> for ComboLeg {
    fn from(leg: ComboLegMetadata) -> Self {
        Self {
            contract_id: leg.contract_id,
            action: leg.action,
            ratio: leg.ratio,
            exchange: leg.exchange,
            ..Default::default()
        }
    }
}

#[must_use]
pub fn contract_to_params(contract: &Contract) -> Params {
    let map = match contract_to_json_with_legs(contract) {
        Value::Object(map) => map.into_iter().collect(),
        _ => IndexMap::new(),
    };

    Params::new(map)
}

pub(crate) fn security_type_to_code(security_type: &SecurityType) -> String {
    IbSecurityType::try_from(security_type).map_or_else(
        |_| security_type.to_string(),
        |security_type| security_type.to_string(),
    )
}

/// Parses an IB contract from a JSON object.
///
/// Reads `comboLegsDescrip`, ignores `comboLegs` and `deltaNeutralContract`, and returns
/// an empty `combo_legs` list and `None` for `delta_neutral_contract`.
///
/// # Errors
///
/// Returns an error if the JSON is not a valid object or if required fields are missing.
pub fn parse_contract_from_json(json: &Value) -> anyhow::Result<Contract> {
    let obj = json
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("Expected JSON object for contract"))?;

    let get_str = |key: &str| -> String {
        obj.get(key)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };

    let contract_id = if let Some(value) = obj.get("conId") {
        let id = value
            .as_u64()
            .and_then(|n| i32::try_from(n).ok())
            .context("Configured contract field 'conId' must be an integer in 0..=2147483647")?;
        // IB also serializes symbol-based contracts with a zero (unspecified) ID.
        if id == 0 {
            let has_selector = [
                "symbol",
                "localSymbol",
                "secType",
                "secId",
                "issuerId",
                "exchange",
                "primaryExchange",
                "tradingClass",
                "currency",
                "lastTradeDateOrContractMonth",
            ]
            .iter()
            .any(|key| {
                obj.get(*key)
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
            });
            anyhow::ensure!(
                has_selector,
                "A zero conId requires another IB contract selector"
            );
        }
        id
    } else {
        0
    };

    let get_f64 = |key: &str| -> f64 { obj.get(key).and_then(|v| v.as_f64()).unwrap_or(0.0) };
    let get_bool = |key: &str| -> bool { obj.get(key).and_then(|v| v.as_bool()).unwrap_or(false) };

    let parse_option_right = |key: &str| -> Option<OptionRight> {
        match IbOptionRight::from_str(&get_str(key)).ok()? {
            IbOptionRight::Call => Some(OptionRight::Call),
            IbOptionRight::Put => Some(OptionRight::Put),
        }
    };

    let parse_security_id_type = |key: &str| -> Option<SecurityIdType> {
        match get_str(key).to_ascii_uppercase().as_str() {
            "CUSIP" => Some(SecurityIdType::Cusip),
            "ISIN" => Some(SecurityIdType::Isin),
            "SEDOL" => Some(SecurityIdType::Sedol),
            "RIC" => Some(SecurityIdType::Ric),
            "FIGI" => Some(SecurityIdType::Figi),
            _ => None,
        }
    };

    let sec_type_str = get_str("secType");

    let security_type = (!sec_type_str.is_empty()).then(|| {
        IbSecurityType::from_str(&sec_type_str).map_or_else(
            |_| SecurityType::Unknown(sec_type_str.clone()),
            IbSecurityType::ibapi_security_type,
        )
    });

    let multiplier = match get_str("multiplier").as_str() {
        "" => None,
        multiplier => Some(
            multiplier
                .parse::<f64>()
                .with_context(|| format!("Invalid contract multiplier '{multiplier}'"))?,
        ),
    };

    let last_trade_date_or_contract_month = parse_json_expiry(
        &get_str("lastTradeDateOrContractMonth"),
        security_type.as_ref(),
    )?;

    Ok(Contract {
        contract_id,
        symbol: Symbol::from(get_str("symbol")),
        security_type,
        last_trade_date_or_contract_month,
        strike: Some(get_f64("strike")).filter(|strike| *strike != 0.0),
        right: parse_option_right("right"),
        multiplier,
        exchange: IBExchange::from(get_str("exchange")),
        currency: IBCurrency::from(get_str("currency")),
        local_symbol: get_str("localSymbol"),
        primary_exchange: IBExchange::from(get_str("primaryExchange")),
        trading_class: get_str("tradingClass"),
        include_expired: get_bool("includeExpired"),
        security_id_type: parse_security_id_type("secIdType"),
        security_id: get_str("secId"),
        last_trade_date: None,
        combo_legs_description: get_str("comboLegsDescrip"),
        combo_legs: Vec::new(),
        delta_neutral_contract: None,
        issuer_id: get_str("issuerId"),
        description: get_str("description"),
    })
}

pub(crate) fn parse_contract_with_legs(json: &Value) -> anyhow::Result<Contract> {
    let mut contract = parse_contract_from_json(json)?;
    contract.combo_legs = if contract.security_type == Some(SecurityType::Spread)
        && let Some(legs) = json.get("comboLegs").filter(|value| !value.is_null())
    {
        serde_json::from_value::<Vec<ComboLegMetadata>>(legs.clone())
            .context("Invalid contract comboLegs")?
            .into_iter()
            .map(ComboLeg::from)
            .collect()
    } else {
        Vec::new()
    };

    Ok(contract)
}

// Reads `lastTradeDateOrContractMonth` from contract JSON. A date with a time and zone, as stored
// by earlier versions, and a bond maturity are kept as text. Anything else that is not
// `YYYYMMDD` or `YYYYMM` is a configuration error.
fn parse_json_expiry(
    raw: &str,
    security_type: Option<&SecurityType>,
) -> anyhow::Result<Option<Expiry>> {
    if raw.is_empty() {
        return Ok(None);
    }

    if let Ok(expiry) = raw.parse() {
        return Ok(Some(expiry));
    }

    let has_date_prefix = raw
        .split_whitespace()
        .next()
        .is_some_and(|date| date.parse::<Expiry>().is_ok());
    anyhow::ensure!(
        has_date_prefix || matches!(security_type, Some(SecurityType::Bond)),
        "Invalid lastTradeDateOrContractMonth '{raw}', expected YYYYMMDD or YYYYMM"
    );

    Ok(Some(Expiry::Unknown(raw.to_string())))
}

/// Parse a configured IB contract with strict field and enum validation.
///
/// # Errors
///
/// Returns an error if a known field has the wrong JSON type, a numeric field is out of range, or
/// an enum value is unknown.
pub fn parse_configured_contract_from_json(json: &Value) -> anyhow::Result<ConfiguredContract> {
    parse_contract_spec(json, true)
}

// Requests also support symbol-based stock lookups with an omitted security type.
pub(crate) fn parse_requested_contract(json: &Value) -> anyhow::Result<Contract> {
    Ok(parse_contract_spec(json, false)?.contract)
}

fn parse_contract_spec(json: &Value, configured: bool) -> anyhow::Result<ConfiguredContract> {
    let obj = json
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("Expected JSON object for configured contract"))?;

    for key in [
        "symbol",
        "lastTradeDateOrContractMonth",
        "multiplier",
        "exchange",
        "currency",
        "localSymbol",
        "primaryExchange",
        "tradingClass",
        "secId",
        "issuerId",
        "description",
        "comboLegsDescrip",
    ] {
        if let Some(value) = obj.get(key)
            && !value.is_string()
        {
            anyhow::bail!("Configured contract field '{key}' must be a string");
        }
    }

    if let Some(value) = obj.get("strike")
        && !value.is_number()
    {
        anyhow::bail!("Configured contract field 'strike' must be a number");
    }

    if let Some(value) = obj.get("includeExpired")
        && !value.is_boolean()
    {
        anyhow::bail!("Configured contract field 'includeExpired' must be a boolean");
    }

    let contract = parse_contract_with_legs(json)?;

    match obj.get("secType") {
        Some(Value::String(security_type)) => {
            IbSecurityType::from_str(security_type)?;
        }
        None | Some(Value::Null) if contract.contract_id > 0 => {}
        None | Some(Value::Null)
            if !configured
                && (!contract.symbol.as_str().trim().is_empty()
                    || !contract.local_symbol.trim().is_empty()
                    || !contract.security_id.trim().is_empty()
                    || !contract.issuer_id.trim().is_empty()) => {}
        None | Some(Value::Null) => anyhow::bail!(
            "Configured contract requires 'secType' as a known IB security type string, or a positive 'conId'"
        ),
        Some(_) => anyhow::bail!("Configured contract field 'secType' must be a string"),
    }

    if let Some(value) = obj.get("right")
        && !value.is_null()
    {
        let right = value
            .as_str()
            .context("Configured contract field 'right' must be a string")?;
        IbOptionRight::from_str(right).context("Invalid IB contract field 'right'")?;
    }

    if let Some(value) = obj.get("secIdType")
        && !value.is_null()
    {
        let security_id_type = value
            .as_str()
            .context("Configured contract field 'secIdType' must be a string")?;

        if !matches!(
            security_id_type.to_ascii_uppercase().as_str(),
            "CUSIP" | "ISIN" | "SEDOL" | "RIC" | "FIGI"
        ) {
            anyhow::bail!("Unknown IB security ID type: {security_id_type}");
        }
    }

    let build_options_chain = configured_bool(obj, KEY_BUILD_OPTIONS_CHAIN)?;
    let build_futures_chain = configured_bool(obj, KEY_BUILD_FUTURES_CHAIN)?;
    let min_expiry_days = configured_u32(obj, KEY_MIN_EXPIRY_DAYS)?;
    let max_expiry_days = configured_u32(obj, KEY_MAX_EXPIRY_DAYS)?;

    let options_chain_exchange = match configured_string(obj, KEY_OPTIONS_CHAIN_EXCHANGE)? {
        Some(exchange) => Some(exchange),
        None => configured_string(obj, KEY_OPTIONS_CHAIN_EXCHANGE_ALT)?,
    };

    Ok(ConfiguredContract {
        contract,
        build_options_chain,
        build_futures_chain,
        min_expiry_days,
        max_expiry_days,
        options_chain_exchange,
    })
}

fn configured_bool(
    obj: &serde_json::Map<String, Value>,
    key: &str,
) -> anyhow::Result<Option<bool>> {
    obj.get(key)
        .map(|value| {
            value
                .as_bool()
                .with_context(|| format!("Configured contract field '{key}' must be a boolean"))
        })
        .transpose()
}

fn configured_u32(obj: &serde_json::Map<String, Value>, key: &str) -> anyhow::Result<Option<u32>> {
    obj.get(key)
        .map(|value| {
            value
                .as_u64()
                .and_then(|days| u32::try_from(days).ok())
                .with_context(|| {
                    format!("Configured contract field '{key}' must be a non-negative integer")
                })
        })
        .transpose()
}

fn configured_string(
    obj: &serde_json::Map<String, Value>,
    key: &str,
) -> anyhow::Result<Option<String>> {
    obj.get(key)
        .map(|value| {
            value
                .as_str()
                .map(ToString::to_string)
                .with_context(|| format!("Configured contract field '{key}' must be a string"))
        })
        .transpose()
}

/// Parse multiple IB contracts from JSON array.
///
/// # Errors
///
/// Returns an error if the JSON string is invalid or if any contract fails to parse.
pub fn parse_contracts_from_json_array(json_str: &str) -> anyhow::Result<Vec<Contract>> {
    let value: Value = serde_json::from_str(json_str).context("Failed to parse JSON string")?;

    let array = value
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("Expected JSON array for contracts"))?;

    let mut contracts = Vec::new();

    for (idx, item) in array.iter().enumerate() {
        match parse_contract_with_legs(item) {
            Ok(contract) => contracts.push(contract),
            Err(e) => {
                log::warn!("Failed to parse contract at index {idx}: {e}");
            }
        }
    }

    Ok(contracts)
}

#[cfg(test)]
mod tests {
    use ibapi::contracts::{ComboLeg, DeltaNeutralContract};
    use rstest::rstest;
    use serde_json::json;

    use super::*;

    #[rstest]
    #[case::string(json!("265598"))]
    #[case::fraction(json!(3.5))]
    #[case::null(json!(null))]
    #[case::boolean(json!(true))]
    #[case::negative(json!(-1))]
    #[case::overflow(json!(4_295_232_894_i64))]
    #[case::large_unsigned(json!(u64::MAX))]
    fn test_contract_rejects_malformed_con_id(#[case] value: Value) {
        let error =
            parse_contract_from_json(&json!({"conId": value, "symbol": "AAPL"})).unwrap_err();
        assert!(error.to_string().contains("conId"), "{error}");
    }

    #[rstest]
    fn test_zero_con_id_cannot_identify_a_contract_on_its_own() {
        let spec = json!({"conId": 0, "build_options_chain": true});
        assert!(parse_contract_from_json(&spec).is_err());
    }

    #[rstest]
    fn test_stock_contract_ignores_combo_legs() {
        let contract =
            parse_contract_from_json(&json!({"secType": "STK", "conId": 265_598, "comboLegs": {}}))
                .unwrap();

        assert_eq!(contract.contract_id, 265_598);
        assert_eq!(contract.security_type, Some(SecurityType::Stock));
        assert_eq!(contract.combo_legs, []);
    }

    #[rstest]
    #[case::absent(json!({"symbol": "AAPL"}), 0)]
    #[case::unqualified(json!({"conId": 0, "symbol": "AAPL"}), 0)]
    #[case::id_only(json!({"conId": 265_598}), 265_598)]
    #[case::largest(json!({"conId": i32::MAX}), i32::MAX)]
    fn test_contract_preserves_valid_con_id(#[case] spec: Value, #[case] expected: i32) {
        assert_eq!(
            parse_contract_from_json(&spec).unwrap().contract_id,
            expected
        );
    }

    #[rstest]
    fn test_contract_metadata_omits_structured_combo_fields() {
        let leg = ComboLeg {
            contract_id: 1001,
            ratio: 1,
            exchange: "SMART".to_string(),
            ..ComboLeg::default()
        };

        let delta_neutral_contract = DeltaNeutralContract {
            contract_id: 1002,
            delta: 0.25,
            price: 173.75,
        };

        let contract = Contract {
            security_type: Some(SecurityType::Spread),
            combo_legs_description: "Option spread".to_string(),
            combo_legs: vec![leg],
            delta_neutral_contract: Some(delta_neutral_contract),
            ..Contract::default()
        };

        let metadata = contract_to_json_value(&contract);

        assert_eq!(metadata["comboLegsDescrip"], "Option spread");
        assert!(metadata.get("comboLegs").is_none());
        assert!(metadata.get("deltaNeutralContract").is_none());
    }

    #[rstest]
    fn test_parse_contract_from_json_ignores_structured_combo_fields() {
        let spec = json!({
            "secType": "BAG",
            "symbol": "SPY",
            "comboLegsDescrip": "Option spread",
            "comboLegs": [{"conId": 1001, "ratio": 1, "action": "BUY", "exchange": "SMART"}],
            "deltaNeutralContract": {"conId": 1002, "delta": 0.25, "price": 173.75},
        });

        let contract = parse_contract_from_json(&spec).unwrap();

        assert_eq!(contract.combo_legs_description, "Option spread");
        assert!(contract.combo_legs.is_empty());
        assert_eq!(contract.delta_neutral_contract, None);
    }
}
