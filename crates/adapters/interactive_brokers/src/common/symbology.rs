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

//! Symbology for converting between Interactive Brokers contracts and Nautilus identifiers.

use std::{collections::HashMap, str::FromStr, sync::LazyLock};

use ibapi::contracts::{Contract, Currency, Exchange, OptionRight, SecurityType, Symbol};
use jiff::{Timestamp, tz::Offset};
use nautilus_model::identifiers::{
    InstrumentId, Symbol as NautilusSymbol, Venue,
    futures::{
        FuturesYearDigits, format_futures_symbol, futures_month, futures_month_code,
        parse_futures_symbol as parse_futures_code, resolve_futures_year,
        resolve_futures_year_from_expiry,
    },
};

use crate::{
    common::enums::{IbOptionRight, IbSecurityType},
    config::SymbologyMethod,
};

/// Converts between IB contracts and Nautilus instrument IDs using one configured method.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Symbology {
    method: SymbologyMethod,
    futures_year_digits: FuturesYearDigits,
    share_class_space: bool,
}

impl Symbology {
    #[must_use]
    pub const fn new(method: SymbologyMethod) -> Self {
        Self {
            method,
            futures_year_digits: FuturesYearDigits::DEFAULT,
            share_class_space: true,
        }
    }

    /// Selects one- or two-digit years for futures instrument IDs.
    #[must_use]
    pub fn with_futures_year_digits(mut self, futures_year_digits: FuturesYearDigits) -> Self {
        self.futures_year_digits = futures_year_digits;
        self
    }

    /// Selects whether simplified stock IDs keep IB's share-class space (`BRK B`) or use a
    /// hyphen (`BRK-B`).
    #[must_use]
    pub fn with_share_class_space(mut self, share_class_space: bool) -> Self {
        self.share_class_space = share_class_space;
        self
    }

    #[must_use]
    pub const fn method(self) -> SymbologyMethod {
        self.method
    }

    /// Converts an IB contract to a Nautilus instrument ID.
    ///
    /// # Errors
    ///
    /// Returns an error if the instrument ID cannot be constructed.
    pub fn instrument_id(
        self,
        contract: &Contract,
        venue: Option<Venue>,
    ) -> anyhow::Result<InstrumentId> {
        if contract.security_type == SecurityType::Stock {
            let symbol = if contract.local_symbol.is_empty() {
                contract.symbol.as_str()
            } else {
                contract.local_symbol.as_str()
            };
            anyhow::ensure!(!symbol.trim().is_empty(), "Missing IB stock symbol");
        }

        let instrument_id = match self.method {
            SymbologyMethod::Simplified => contract_to_instrument_id_simplified(
                contract,
                venue,
                self.futures_year_digits,
                self.share_class_space,
            ),
            SymbologyMethod::Raw => {
                contract_to_instrument_id_raw(contract, venue, self.futures_year_digits)
            }
        };

        Ok(instrument_id)
    }

    /// Converts a Nautilus instrument ID to an IB contract.
    ///
    /// # Errors
    ///
    /// Returns an error if the identifier format is unsupported.
    pub fn contract(
        self,
        instrument_id: InstrumentId,
        exchange: Option<&str>,
    ) -> anyhow::Result<Contract> {
        self.contract_with_currency(instrument_id, exchange, None)
    }

    pub(crate) fn contract_with_currency(
        self,
        instrument_id: InstrumentId,
        exchange: Option<&str>,
        currency: Option<&str>,
    ) -> anyhow::Result<Contract> {
        if instrument_id.venue.as_str() == "OPRA" {
            let symbol = instrument_id
                .symbol
                .as_str()
                .strip_suffix("=OPT")
                .unwrap_or(instrument_id.symbol.as_str());

            if !is_canonical_occ_option_symbol(symbol) {
                anyhow::bail!("Invalid OPRA option symbol: {symbol}");
            }
        }

        let reference_year = i32::from(Offset::UTC.to_datetime(Timestamp::now()).year());
        Ok(instrument_id_to_contract(
            instrument_id,
            exchange,
            self.futures_year_digits,
            reference_year,
            currency,
        ))
    }
}

impl From<SymbologyMethod> for Symbology {
    fn from(method: SymbologyMethod) -> Self {
        Self::new(method)
    }
}

fn ib_option_right_to_option_right(right: IbOptionRight) -> OptionRight {
    match right {
        IbOptionRight::Call => OptionRight::Call,
        IbOptionRight::Put => OptionRight::Put,
    }
}

/// Convert an IB Contract to an `InstrumentId` using simplified symbology.
///
/// This implements `IB_SIMPLIFIED` symbology: clean, readable symbols.
/// For example:
/// - STK: "AAPL" -> "AAPL.SMART"
/// - CASH: "EUR.USD" -> "EUR/USD.IDEALPRO"
/// - FUT: "ESM23" -> "ESM23.GLOBEX"
/// - OPT: "AAPL230120C00150000" -> "AAPL230120C00150000.SMART"
/// - IND: "SPX" -> "^SPX.SMART"
fn contract_to_instrument_id_simplified(
    contract: &Contract,
    venue: Option<Venue>,
    futures_year_digits: FuturesYearDigits,
    share_class_space: bool,
) -> InstrumentId {
    let venue = venue.unwrap_or_else(|| {
        // For Index and Future, use contract exchange when set (e.g. ESTX50 -> EUREX, FESX -> EUREX).
        match contract.security_type {
            SecurityType::Index => {
                if !contract.exchange.as_str().is_empty() && contract.exchange.as_str() != "SMART" {
                    Venue::from(contract.exchange.as_str())
                } else {
                    Venue::from("SMART")
                }
            }
            SecurityType::Future => {
                if !contract.exchange.as_str().is_empty() && contract.exchange.as_str() != "SMART" {
                    Venue::from(contract.exchange.as_str())
                } else {
                    Venue::from("GLOBEX")
                }
            }
            SecurityType::ForexPair => Venue::from("IDEALPRO"),
            SecurityType::Crypto => derive_crypto_venue(contract),
            SecurityType::Stock => Venue::from("SMART"),
            SecurityType::Option | SecurityType::FuturesOption => {
                if !contract.exchange.as_str().is_empty() && contract.exchange.as_str() != "SMART" {
                    Venue::from(contract.exchange.as_str())
                } else {
                    Venue::from("SMART")
                }
            }
            SecurityType::CFD => Venue::from("IBCFD"),
            SecurityType::Commodity => Venue::from("IBCMDTY"),
            SecurityType::Bond => Venue::from("SMART"),
            _ => Venue::from("SMART"),
        }
    });

    let symbol = match contract.security_type {
        SecurityType::Stock => {
            // STK: Use localSymbol, keeping a share-class space (BRK B) unless configured to
            // use a hyphen (BRK-B); fallback to symbol
            let symbol_str = if contract.local_symbol.is_empty() {
                contract.symbol.as_str().to_string()
            } else if share_class_space {
                contract.local_symbol.as_str().to_string()
            } else {
                contract.local_symbol.as_str().replace(' ', "-")
            };

            NautilusSymbol::from(symbol_str.as_str())
        }
        SecurityType::Index => {
            // IND: Prefix with ^
            let base = if contract.local_symbol.is_empty() {
                contract.symbol.as_str()
            } else {
                contract.local_symbol.as_str()
            };

            NautilusSymbol::from(format!("^{base}").as_str())
        }
        SecurityType::Option => {
            // OPT: Preserve OCC 6-character root padding when present.
            let symbol_str = if contract.local_symbol.is_empty() {
                format!(
                    "{} {} {} {}",
                    contract.right.map_or("", |right| right.as_str()),
                    contract.trading_class.as_str(),
                    contract.last_trade_date_or_contract_month.as_str(),
                    format_option_strike(contract.strike),
                )
            } else {
                normalize_option_symbol(contract.local_symbol.as_str())
            };

            NautilusSymbol::from(symbol_str.as_str())
        }
        SecurityType::ForexPair | SecurityType::Crypto => {
            // CASH/CRYPTO: Replace dots with slashes (e.g., "EUR.USD" -> "EUR/USD")
            let symbol_str = if contract.local_symbol.is_empty() {
                format!(
                    "{}/{}",
                    contract.symbol.as_str(),
                    contract.currency.as_str()
                )
            } else {
                contract.local_symbol.as_str().replace('.', "/")
            };

            NautilusSymbol::from(symbol_str.as_str())
        }
        SecurityType::Future => {
            if futures_year_digits == FuturesYearDigits::Two {
                match futures_symbol_from_contract(contract, futures_year_digits) {
                    Ok(symbol) => {
                        return InstrumentId::new(NautilusSymbol::from(symbol), venue);
                    }
                    Err(e) => tracing::warn!(
                        "Falling back to legacy futures symbol for local symbol '{}': {e}",
                        contract.local_symbol
                    ),
                }
            }

            // FUT: Use localSymbol if available; else symbol + trading_class + expiry (e.g. ESTX50 FESX 20240315).
            if contract.local_symbol.is_empty() {
                if !contract.trading_class.is_empty()
                    && !contract.last_trade_date_or_contract_month.is_empty()
                {
                    let symbol_str = format!(
                        "{} {} {}",
                        contract.symbol.as_str(),
                        contract.trading_class.as_str(),
                        contract.last_trade_date_or_contract_month.as_str()
                    );
                    NautilusSymbol::from(symbol_str.as_str())
                } else if !contract.last_trade_date_or_contract_month.is_empty() {
                    let expiry = contract.last_trade_date_or_contract_month.as_str();
                    let symbol_str = format!("{}{}", contract.symbol.as_str(), expiry);
                    NautilusSymbol::from(symbol_str.as_str())
                } else {
                    NautilusSymbol::from(contract.symbol.as_str())
                }
            } else {
                NautilusSymbol::from(contract.local_symbol.as_str())
            }
        }
        SecurityType::FuturesOption => {
            if futures_year_digits == FuturesYearDigits::Two {
                match futures_symbol_from_contract(contract, futures_year_digits) {
                    Ok(symbol) => {
                        return InstrumentId::new(NautilusSymbol::from(symbol), venue);
                    }
                    Err(e) => tracing::warn!(
                        "Falling back to legacy futures option symbol for local symbol '{}': {e}",
                        contract.local_symbol
                    ),
                }
            }

            // FOP: Preserve IB local symbol spacing, matching Python simplified symbology.
            if contract.local_symbol.is_empty() {
                // Fallback construction
                let expiry = contract.last_trade_date_or_contract_month.as_str();
                let right = contract.right.map_or("P", |right| right.as_str());
                let strike_str = format!("{}", contract.strike as i64);
                let symbol_str = format!(
                    "{}{} {}{}",
                    contract.symbol.as_str(),
                    expiry,
                    right,
                    strike_str
                );
                NautilusSymbol::from(symbol_str.as_str())
            } else {
                NautilusSymbol::from(contract.local_symbol.as_str())
            }
        }
        SecurityType::CFD => {
            // CFD: If localSymbol matches EUR.USD pattern, convert to EUR/USD, else use symbol with spaces as hyphens
            if !contract.local_symbol.is_empty() && contract.local_symbol.contains('.') {
                let cash_like = contract.local_symbol.as_str().replace('.', "/");
                NautilusSymbol::from(cash_like.as_str())
            } else {
                let symbol_str = contract.symbol.as_str().replace(' ', "-");
                NautilusSymbol::from(symbol_str.as_str())
            }
        }
        SecurityType::Commodity => {
            // CMDTY: Replace spaces with hyphens
            let symbol_str = contract.symbol.as_str().replace(' ', "-");
            NautilusSymbol::from(symbol_str.as_str())
        }
        SecurityType::Bond => {
            // BOND: Use localSymbol or symbol
            let symbol_str = if contract.local_symbol.is_empty() {
                contract.symbol.as_str()
            } else {
                contract.local_symbol.as_str()
            };

            NautilusSymbol::from(symbol_str)
        }
        _ => {
            // Default: use localSymbol or symbol
            let symbol_str = if contract.local_symbol.is_empty() {
                contract.symbol.as_str()
            } else {
                contract.local_symbol.as_str()
            };

            NautilusSymbol::from(symbol_str)
        }
    };

    InstrumentId::new(symbol, venue)
}

/// Convert an IB Contract to an `InstrumentId` using raw symbology.
///
/// This implements `IB_RAW` symbology: preserves IB raw format with security type suffix.
/// For example:
/// - "AAPL=STK.SMART"
/// - "EUR.USD=CASH.IDEALPRO"
/// - "ESM23=FUT.GLOBEX"
fn contract_to_instrument_id_raw(
    contract: &Contract,
    venue: Option<Venue>,
    futures_year_digits: FuturesYearDigits,
) -> InstrumentId {
    let venue = venue.unwrap_or_else(|| match contract.security_type {
        SecurityType::ForexPair => Venue::from("IDEALPRO"),
        SecurityType::Crypto => derive_crypto_venue(contract),
        SecurityType::Stock => Venue::from("SMART"),
        SecurityType::Option => Venue::from("SMART"),
        SecurityType::FuturesOption => Venue::from("SMART"),
        SecurityType::Future => Venue::from("GLOBEX"),
        SecurityType::Index => Venue::from("SMART"),
        SecurityType::CFD => Venue::from("IBCFD"),
        SecurityType::Commodity => Venue::from("IBCMDTY"),
        SecurityType::Bond => Venue::from("SMART"),
        _ => Venue::from("SMART"),
    });

    let local_symbol = if futures_year_digits == FuturesYearDigits::Two
        && matches!(
            contract.security_type,
            SecurityType::Future | SecurityType::FuturesOption
        ) {
        match futures_symbol_from_contract(contract, futures_year_digits) {
            Ok(symbol) => symbol,
            Err(e) => {
                tracing::warn!(
                    "Falling back to legacy futures symbol for local symbol '{}': {e}",
                    contract.local_symbol
                );
                legacy_raw_local_symbol(contract)
            }
        }
    } else if contract.local_symbol.is_empty() {
        contract.symbol.as_str().to_string()
    } else {
        contract.local_symbol.as_str().to_string()
    };

    let sec_type_str = IbSecurityType::try_from(&contract.security_type).map_or_else(
        |_| "OTHER".to_string(),
        |security_type| security_type.to_string(),
    );

    let symbol_str = format!("{local_symbol}={sec_type_str}");
    let symbol = NautilusSymbol::from(symbol_str.as_str());
    InstrumentId::new(symbol, venue)
}

fn legacy_raw_local_symbol(contract: &Contract) -> String {
    if contract.local_symbol.is_empty() {
        contract.symbol.as_str().to_string()
    } else {
        contract.local_symbol.as_str().to_string()
    }
}

/// Venue to IB exchange mappings.
/// Maps MIC venue codes to lists of IB exchange codes used by Interactive Brokers.
pub static VENUE_MEMBERS: LazyLock<HashMap<&'static str, Vec<&'static str>>> =
    LazyLock::new(|| {
        let mut map = HashMap::new();
        // ICE Endex
        map.insert("NDEX", vec!["ENDEX"]);
        // CME Group Exchanges
        map.insert("XCME", vec!["CME"]);
        map.insert("XCEC", vec!["COMEX"]);
        map.insert("XFXS", vec!["CME"]);
        // Chicago Board of Trade Segments
        map.insert("XCBT", vec!["CBOT"]);
        map.insert("CBCM", vec!["CBOT"]);
        // New York Mercantile Exchange Segments
        map.insert("XNYM", vec!["NYMEX"]);
        map.insert("NYUM", vec!["NYMEX"]);
        // ICE Futures US (formerly NYBOT)
        map.insert("IFUS", vec!["NYBOT"]);
        // GLBX, Name used by databento
        map.insert("GLBX", vec!["CBOT", "CME", "NYBOT", "NYMEX"]);
        // US Major Exchanges & Index Venues
        map.insert("XNAS", vec!["NASDAQ"]);
        map.insert("XNYS", vec!["NYSE"]);
        map.insert("ARCX", vec!["ARCA"]);
        map.insert("BATS", vec!["BATS"]);
        map.insert("IEXG", vec!["IEX"]);
        map.insert("XCBO", vec!["CBOE"]);
        map.insert("XCBF", vec!["CFE"]);
        // Canadian Exchanges
        map.insert("XTSE", vec!["TSX"]);
        // ICE Europe Exchanges
        map.insert("IFEU", vec!["ICEEU", "ICEEUSOFT", "IPE"]);
        // European Exchanges
        map.insert("XLON", vec!["LSE"]);
        map.insert("XPAR", vec!["SBF"]);
        map.insert("XETR", vec!["IBIS"]);
        map.insert("XEUR", vec!["DTB", "EUREX", "SOFFEX"]);
        map.insert("XAMS", vec!["AEB"]);
        map.insert("XBRU", vec!["EBS"]);
        map.insert("XBRD", vec!["BELFOX"]);
        map.insert("XLIS", vec!["BVLP"]);
        map.insert("XDUB", vec!["IRE"]);
        map.insert("XOSL", vec!["OSL"]);
        map.insert("XSWX", vec!["EBS", "SIX", "SWX"]);
        map.insert("XSVX", vec!["VRTX"]);
        map.insert("XMIL", vec!["BIT", "BVME", "IDEM"]);
        map.insert("XMAD", vec!["MDRD", "BME"]);
        map.insert("DXEX", vec!["BATEEN"]);
        map.insert("XWBO", vec!["WBAG"]);
        map.insert("XBUD", vec!["BUX"]);
        map.insert("XPRA", vec!["PRA"]);
        map.insert("XWAR", vec!["WSE"]);
        map.insert("XIST", vec!["ISE"]);
        // Nasdaq Nordic Exchanges
        map.insert("XSTO", vec!["SFB"]);
        map.insert("XCSE", vec!["KFB"]);
        map.insert("XHEL", vec!["HMB"]);
        map.insert("XICE", vec!["ISB"]);
        // Asia-Pacific Exchanges
        map.insert("XASX", vec!["ASX"]);
        map.insert("XHKG", vec!["SEHK"]);
        map.insert("XHKF", vec!["HKFE"]);
        map.insert("XSES", vec!["SGX"]);
        map.insert("XOSE", vec!["OSE.JPN"]);
        map.insert("XTKS", vec!["TSEJ", "TSE.JPN"]);
        map.insert("XKRX", vec!["KSE", "KRX"]);
        map.insert("XTAI", vec!["TASE", "TWSE"]);
        map.insert("XSHG", vec!["SEHKNTL", "SSE"]);
        map.insert("XSHE", vec!["SEHKSZSE"]);
        map.insert("XNSE", vec!["NSE"]);
        map.insert("XBOM", vec!["BSE"]);
        // Other Derivatives Exchanges
        map.insert("XSFE", vec!["SNFE"]);
        map.insert("XMEX", vec!["MEXDER"]);
        // African, Middle Eastern, South American Exchanges
        map.insert("XJSE", vec!["JSE"]);
        map.insert("XBOG", vec!["BVC"]);
        map.insert("XTAE", vec!["TASE"]);
        map.insert("BVMF", vec!["BVMF"]);
        map
    });

/// Returns `true` if the contract is a cryptocurrency contract.
///
/// Centralizes the crypto check used to gate crypto-specific request handling
/// (e.g. the `AGGTRADES` `whatToShow` rule - see
/// [`crate::data::convert::price_type_to_ib_what_to_show_for_security`]).
#[must_use]
pub fn is_crypto_contract(contract: &Contract) -> bool {
    matches!(contract.security_type, SecurityType::Crypto)
}

/// Derives the venue for a crypto contract.
///
/// IB routes crypto to multiple venues; both PAXOS and ZEROHASH are live (which one
/// applies depends on the account/region). Uses the contract's actual exchange when
/// set (e.g. ZEROHASH or PAXOS), falling back to PAXOS when it is unspecified.
#[must_use]
pub fn derive_crypto_venue(contract: &Contract) -> Venue {
    if !contract.exchange.as_str().is_empty() && contract.exchange.as_str() != "SMART" {
        Venue::from(contract.exchange.as_str())
    } else {
        Venue::from("PAXOS")
    }
}

#[must_use]
pub fn possible_exchanges_for_venue(venue: &str) -> Vec<String> {
    if venue == "OPRA" {
        return vec!["SMART".to_string()];
    }

    if let Some(exchanges) = VENUE_MEMBERS.get(venue) {
        return exchanges
            .iter()
            .map(|exchange| (*exchange).to_string())
            .collect();
    }

    vec![venue.to_string()]
}

/// Returns the IB exchanges to request an instrument's contract details on.
///
/// An OCC option is requested on SMART, as an OPRA option is, since its venue can map to an IB
/// exchange code that carries no options (XNAS to NASDAQ). Other instruments go by their venue.
#[must_use]
pub(crate) fn possible_exchanges_for_instrument(instrument_id: &InstrumentId) -> Vec<String> {
    if is_canonical_occ_option_symbol(instrument_id.symbol.as_str()) {
        return vec!["SMART".to_string()];
    }

    possible_exchanges_for_venue(instrument_id.venue.as_str())
}

/// Venue lists for different asset classes
const VENUES_CASH: &[&str] = &["IDEALPRO"];
// IB routes crypto to both PAXOS and ZEROHASH (which one applies depends on the
// account/region); accept both.
const VENUES_CRYPTO: &[&str] = &["PAXOS", "ZEROHASH"];
const VENUES_OPT: &[&str] = &["SMART", "EUREX"];
const VENUES_FUT: &[&str] = &[
    "BELFOX",
    "GLOBEX",
    "CBOT",
    "CFE",
    "CME",
    "COMEX",
    "CBOE",
    "DTB",
    "EUREX",
    "HKFE",
    "ICE",
    "ICEEU",
    "ICEEUSOFT",
    "IDEM",
    "IPE",
    "KCBT",
    "MEXDER",
    "MGE",
    "NYBOT",
    "NYMEX",
    "OSE.JPN",
    "SNFE",
    "SOFFEX",
    "VRTX",
    "CMECRYPTO",
    "NYMEXMETALS",
    "NYMEXNG",
    "NYMEXENERGY",
    "CMEPRECIOUS",
    "CMECURRENCY",
    "CMEINDEX",
    "CMEWEATHER",
    "CMEINTEREST",
    "CMEFLOOR",
    "CBOTFLOOR",
    "NYMEXFLOOR",
    "NYBOTFLOOR",
    "CFEFLOOR",
    "CMEOPTIONS",
    "CBOTOPTIONS",
    "NYMEXOPTIONS",
    "NYBOTOPTIONS",
    "ECBOT",
];
const VENUES_CFD: &[&str] = &["IBCFD"];
const VENUES_CMDTY: &[&str] = &["IBCMDTY"];

fn venue_matches(venue_str: &str, venues: &[&str]) -> bool {
    venues.contains(&venue_str)
        || VENUE_MEMBERS
            .get(venue_str)
            .is_some_and(|exchanges| exchanges.iter().any(|exchange| venues.contains(exchange)))
}

fn is_option_venue(venue: &str) -> bool {
    venue == "OPRA" || venue_matches(venue, VENUES_OPT)
}

pub(crate) fn is_canonical_occ_option_symbol(symbol: &str) -> bool {
    let bytes = symbol.as_bytes();
    if bytes.len() != 21 || !symbol.is_ascii() {
        return false;
    }

    let root = &bytes[..6];
    let root_len = root.iter().position(|byte| *byte == b' ').unwrap_or(6);

    root_len > 0
        && root[..root_len].iter().all(u8::is_ascii_graphic)
        && root[root_len..].iter().all(|byte| *byte == b' ')
        && bytes[6..12].iter().all(u8::is_ascii_digit)
        && matches!(bytes[12], b'C' | b'P')
        && bytes[13..].iter().all(u8::is_ascii_digit)
}

/// Futures month codes mapping (F=Jan, G=Feb, H=Mar, J=Apr, K=May, M=Jun, N=Jul, Q=Aug, U=Sep, V=Oct, X=Nov, Z=Dec)
/// This constant is kept for potential future use in more complex parsing scenarios.
#[allow(dead_code)]
const FUTURES_MONTH_CODES: &[(char, &str)] = &[
    ('F', "01"),
    ('G', "02"),
    ('H', "03"),
    ('J', "04"),
    ('K', "05"),
    ('M', "06"),
    ('N', "07"),
    ('Q', "08"),
    ('U', "09"),
    ('V', "10"),
    ('X', "11"),
    ('Z', "12"),
];

/// Returns the venue for the longest `symbol_to_mic_venue` prefix that matches the contract symbol.
#[must_use]
pub fn symbol_mic_venue(
    contract: &Contract,
    symbol_to_mic_venue: &std::collections::HashMap<String, String>,
) -> Option<String> {
    let symbol = contract.symbol.as_str();
    symbol_to_mic_venue
        .iter()
        .filter(|(symbol_prefix, _)| symbol.starts_with(symbol_prefix.as_str()))
        .max_by_key(|(symbol_prefix, _)| symbol_prefix.len())
        .map(|(_, symbol_venue)| symbol_venue.clone())
}

/// Determine venue from contract using provider configuration.
///
/// This implements the same logic as Python's `determine_venue_from_contract`:
/// 1. Check symbol-specific venue mapping first (prefix matching)
/// 2. Use `VENUE_MEMBERS` mapping if `convert_exchange_to_mic_venue` is enabled
/// 3. Fall back to exchange
pub fn determine_venue_from_contract(
    contract: &Contract,
    symbol_to_mic_venue: &std::collections::HashMap<String, String>,
    convert_exchange_to_mic_venue: bool,
    valid_exchanges: Option<&str>,
) -> String {
    if matches!(contract.security_type, SecurityType::CFD) {
        return "IBCFD".to_string();
    }

    if matches!(contract.security_type, SecurityType::Commodity) {
        return "IBCMDTY".to_string();
    }

    if let Some(venue) = symbol_mic_venue(contract, symbol_to_mic_venue) {
        return venue;
    }

    // Use the exchange from the contract (primaryExchange if exchange is SMART)
    let mut exchange = if contract.exchange.as_str() == "SMART"
        && !contract.primary_exchange.as_str().is_empty()
        && contract.primary_exchange.as_str() != "SMART"
    {
        contract.primary_exchange.as_str().to_string()
    } else {
        contract.exchange.as_str().to_string()
    };

    if exchange == "SMART"
        && let Some(valid_exchanges) = valid_exchanges
    {
        let parts: Vec<&str> = valid_exchanges
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect();

        if let Some(chosen) = parts.iter().find(|part| **part != "SMART") {
            exchange = (*chosen).to_string();
        } else if let Some(first) = parts.first() {
            exchange = (*first).to_string();
        }
    }

    if convert_exchange_to_mic_venue && let Some(venue) = exchange_to_mic_venue(&exchange) {
        return venue;
    }

    exchange
}

/// Convert an Interactive Brokers exchange code to a MIC venue when known.
#[must_use]
pub fn exchange_to_mic_venue(exchange: &str) -> Option<String> {
    // Prefer operating MICs where CME Group exchanges have multiple venue entries
    ["XCME", "XCBT", "XNYM"]
        .iter()
        .chain(VENUE_MEMBERS.keys())
        .find_map(|venue| {
            VENUE_MEMBERS[*venue]
                .contains(&exchange)
                .then(|| (*venue).to_string())
        })
}

/// Convert a NautilusTrader `InstrumentId` to an Interactive Brokers `Contract`.
///
/// This function handles all instrument types:
/// - Stocks (STK)
/// - Options (OPT)
/// - Futures (FUT, CONTFUT)
/// - Futures Options (FOP)
/// - Forex (CASH)
/// - Crypto (CRYPTO)
/// - CFDs (CFD)
/// - Commodities (CMDTY)
/// - Indices (IND)
/// - Option Spreads (BAG) - requires contract details map
fn instrument_id_to_contract(
    instrument_id: InstrumentId,
    exchange: Option<&str>,
    futures_year_digits: FuturesYearDigits,
    reference_year: i32,
    currency: Option<&str>,
) -> Contract {
    let venue_str = instrument_id.venue.to_string();

    let derived_exchange = if venue_str == "OPRA" {
        "SMART"
    } else {
        VENUE_MEMBERS
            .get(venue_str.as_str())
            .and_then(|exchanges| exchanges.first().copied())
            .or_else(|| {
                if venue_matches(venue_str.as_str(), VENUES_CASH)
                    || venue_matches(venue_str.as_str(), VENUES_CRYPTO)
                    || venue_matches(venue_str.as_str(), VENUES_OPT)
                    || venue_matches(venue_str.as_str(), VENUES_FUT)
                {
                    Some(venue_str.as_str())
                } else {
                    None
                }
            })
            .unwrap_or("SMART")
    };

    let exchange_str = exchange.unwrap_or(derived_exchange);
    let symbol_str = instrument_id.symbol.as_str();

    if let Some(contract) = instrument_id_to_ib_contract_raw(
        &instrument_id,
        exchange,
        futures_year_digits,
        reference_year,
        currency,
    ) {
        return contract;
    }

    // Handle spreads (BAG contracts) - requires contract details, so we skip for now
    // This should be handled by the instrument provider which has access to contract details
    // if symbol_str.contains(":") {
    //     return create_bag_contract(instrument_id, exchange_str);
    // }

    // Handle Forex (CASH)
    if venue_matches(venue_str.as_str(), VENUES_CASH)
        && let Some(captures) = parse_cash_symbol(symbol_str)
    {
        return Contract {
            symbol: Symbol::from(&captures.base),
            security_type: SecurityType::ForexPair,
            exchange: Exchange::from(exchange_str),
            currency: Currency::from(&captures.quote),
            local_symbol: format!("{}.{}", captures.base, captures.quote),
            ..Default::default()
        };
    }

    // Handle Crypto
    if venue_matches(venue_str.as_str(), VENUES_CRYPTO)
        && let Some(captures) = parse_crypto_symbol(symbol_str)
    {
        return Contract {
            symbol: Symbol::from(&captures.base),
            security_type: SecurityType::Crypto,
            exchange: Exchange::from(exchange_str),
            currency: Currency::from(&captures.quote),
            local_symbol: format!("{}.{}", captures.base, captures.quote),
            ..Default::default()
        };
    }

    // IB resolves an OCC option by its local symbol alone on SMART, so a symbol in OCC form is
    // requested there whatever its venue unless an exchange is passed. Its venue can map to an
    // exchange that also lists futures (CBOE) or carries no options (NASDAQ). Its root is the
    // trading class and its date the expiration, which IB does not match when the last trade
    // date differs (an AM-settled index option), so nothing is derived.
    if venue_str == "OPRA" || is_canonical_occ_option_symbol(symbol_str) {
        return Contract {
            security_type: SecurityType::Option,
            exchange: Exchange::from(exchange.unwrap_or("SMART")),
            currency: Currency::from("USD"),
            local_symbol: symbol_str.to_string(),
            ..Default::default()
        };
    }

    // Handle Options (OPT)
    if is_option_venue(venue_str.as_str()) {
        if let Some(opt) = parse_option_symbol(symbol_str) {
            return Contract {
                symbol: Symbol::from(&opt.symbol),
                security_type: SecurityType::Option,
                exchange: Exchange::from(exchange_str),
                currency: Currency::from("USD"), // Will be resolved from contract details
                local_symbol: opt.local_symbol,
                last_trade_date_or_contract_month: opt.expiry,
                strike: opt.strike_value,
                right: Some(opt.right),
                ..Default::default()
            };
        }

        if let Some(opt) = parse_named_option_symbol(symbol_str) {
            return Contract {
                symbol: Symbol::from(&opt.trading_class),
                security_type: SecurityType::Option,
                exchange: Exchange::from(exchange_str),
                currency: Currency::from("USD"),
                trading_class: opt.trading_class,
                last_trade_date_or_contract_month: opt.expiry,
                strike: opt.strike_value,
                right: Some(opt.right),
                ..Default::default()
            };
        }
    }

    // Handle Futures and Futures Options
    if venue_matches(venue_str.as_str(), VENUES_FUT) {
        if let Some(fut) = parse_named_futures_symbol(symbol_str) {
            return Contract {
                symbol: Symbol::from(&fut.underlying),
                security_type: SecurityType::Future,
                exchange: Exchange::from(exchange_str),
                currency: Currency::from("USD"),
                trading_class: fut.trading_class,
                last_trade_date_or_contract_month: fut.expiry,
                ..Default::default()
            };
        }

        // Check for continuous futures (underlying only, no expiry)
        // IB uses FUT with no expiry date to represent continuous futures
        if is_futures_underlying(symbol_str) {
            return Contract {
                symbol: Symbol::from(symbol_str),
                security_type: SecurityType::ContinuousFuture,
                exchange: Exchange::from(exchange_str),
                currency: Currency::from("USD"), // Will be resolved from contract details
                ..Default::default()
            };
        }

        if futures_year_digits == FuturesYearDigits::Two
            && let Some(contract) = futures_contract_from_symbol(
                symbol_str,
                SecurityType::FuturesOption,
                exchange_str,
                reference_year,
                currency,
            )
        {
            return contract;
        }

        // Check for Futures Options (FOP)
        if validate_futures_option_symbol(symbol_str).is_some() {
            return Contract {
                security_type: SecurityType::FuturesOption,
                exchange: Exchange::from(exchange_str),
                currency: Currency::from("USD"),
                local_symbol: symbol_str.to_string(),
                ..Default::default()
            };
        }

        if futures_year_digits == FuturesYearDigits::Two
            && let Some(contract) = futures_contract_from_symbol(
                symbol_str,
                SecurityType::Future,
                exchange_str,
                reference_year,
                currency,
            )
        {
            return contract;
        }

        // Check for regular Futures (FUT)
        if parse_futures_month_and_year(symbol_str).is_some() {
            return Contract {
                security_type: SecurityType::Future,
                exchange: Exchange::from(exchange_str),
                currency: Currency::from("USD"),
                local_symbol: symbol_str.to_string(),
                ..Default::default()
            };
        }
    }

    // Handle CFDs
    if venue_matches(venue_str.as_str(), VENUES_CFD) {
        if let Some(captures) =
            parse_cash_symbol(symbol_str).or_else(|| parse_cfd_cash_symbol(symbol_str))
        {
            return Contract {
                symbol: Symbol::from(&captures.base),
                security_type: SecurityType::CFD,
                exchange: Exchange::from("SMART"),
                currency: Currency::from(&captures.quote),
                local_symbol: format!("{}.{}", captures.base, captures.quote),
                ..Default::default()
            };
        } else {
            // CFD with space-separated symbol
            let symbol_clean = symbol_str.replace('-', " ");

            return Contract {
                symbol: Symbol::from(&symbol_clean),
                security_type: SecurityType::CFD,
                exchange: Exchange::from("SMART"),
                currency: Currency::from(""),
                ..Default::default()
            };
        }
    }

    // Handle Commodities
    if VENUES_CMDTY.contains(&venue_str.as_str()) {
        let symbol_clean = symbol_str.replace('-', " ");

        return Contract {
            symbol: Symbol::from(&symbol_clean),
            security_type: SecurityType::Commodity,
            exchange: Exchange::from("SMART"),
            currency: Currency::from(""),
            ..Default::default()
        };
    }

    // Handle Indices (symbols starting with ^)
    if let Some(local_symbol) = symbol_str.strip_prefix('^') {
        return Contract {
            symbol: Symbol::from(local_symbol),
            security_type: SecurityType::Index,
            exchange: Exchange::from(exchange_str),
            currency: Currency::from("USD"),
            local_symbol: local_symbol.into(),
            ..Default::default()
        };
    }

    // Default to Stock (STK)
    let symbol_clean = symbol_str.replace('-', " ");

    Contract {
        symbol: Symbol::from(&symbol_clean),
        security_type: SecurityType::Stock,
        exchange: Exchange::from("SMART"),
        currency: Currency::from(""), // Will be resolved from contract details
        primary_exchange: stock_primary_exchange(exchange_str),
        ..Default::default()
    }
}

fn instrument_id_to_ib_contract_raw(
    instrument_id: &InstrumentId,
    exchange: Option<&str>,
    futures_year_digits: FuturesYearDigits,
    reference_year: i32,
    currency: Option<&str>,
) -> Option<Contract> {
    let (local_symbol, sec_type_code) = instrument_id.symbol.as_str().rsplit_once('=')?;

    let venue_exchange = instrument_id.venue.as_str().replace('/', ".");
    let security_type = IbSecurityType::from_str(sec_type_code)
        .ok()
        .map(IbSecurityType::ibapi_security_type)?;

    let default_exchange =
        if security_type == SecurityType::Option && instrument_id.venue.as_str() == "OPRA" {
            "SMART"
        } else {
            venue_exchange.as_str()
        };

    let exchange_str = exchange.unwrap_or(default_exchange);

    if futures_year_digits == FuturesYearDigits::Two
        && matches!(
            security_type,
            SecurityType::Future | SecurityType::FuturesOption
        )
        && let Some(contract) = futures_contract_from_symbol(
            local_symbol,
            security_type.clone(),
            exchange_str,
            reference_year,
            currency,
        )
    {
        return Some(contract);
    }

    let contract = match security_type {
        SecurityType::Stock => Contract {
            security_type,
            exchange: Exchange::from("SMART"),
            primary_exchange: stock_primary_exchange(exchange_str),
            local_symbol: local_symbol.to_string(),
            ..Default::default()
        },
        SecurityType::CFD | SecurityType::Commodity => Contract {
            security_type,
            exchange: Exchange::from("SMART"),
            currency: Currency::from(""),
            local_symbol: local_symbol.to_string(),
            ..Default::default()
        },
        SecurityType::Index => Contract {
            security_type,
            exchange: Exchange::from(exchange_str),
            local_symbol: local_symbol.to_string(),
            ..Default::default()
        },
        _ => Contract {
            security_type,
            exchange: Exchange::from(exchange_str),
            local_symbol: local_symbol.to_string(),
            ..Default::default()
        },
    };

    Some(contract)
}

fn stock_primary_exchange(exchange: &str) -> Exchange {
    match exchange {
        "SMART" => Exchange::from(""),
        exchange => Exchange::from(exchange),
    }
}

/// Currency pair captures
struct CurrencyPair {
    base: String,
    quote: String,
}

/// Parse cash/forex symbol like "EUR/USD"
fn parse_cash_symbol(symbol: &str) -> Option<CurrencyPair> {
    if let Some((base, quote)) = symbol.split_once('/')
        && base.len() == 3
        && quote.len() == 3
    {
        return Some(CurrencyPair {
            base: base.to_string(),
            quote: quote.to_string(),
        });
    }

    None
}

/// Parse crypto symbol like "BTC/USD".
fn parse_crypto_symbol(symbol: &str) -> Option<CurrencyPair> {
    if let Some((base, quote)) = symbol.split_once('/')
        && !base.is_empty()
        && base.chars().all(|ch| ch.is_ascii_uppercase())
        && quote.len() == 3
        && quote.chars().all(|ch| ch.is_ascii_uppercase())
    {
        return Some(CurrencyPair {
            base: base.to_string(),
            quote: quote.to_string(),
        });
    }

    None
}

/// Parse CFD cash symbol like "EUR.USD"
fn parse_cfd_cash_symbol(symbol: &str) -> Option<CurrencyPair> {
    if let Some((base, quote)) = symbol.split_once('.')
        && base.len() == 3
        && quote.len() == 3
    {
        return Some(CurrencyPair {
            base: base.to_string(),
            quote: quote.to_string(),
        });
    }

    None
}

/// Option symbol captures
struct OptionSymbol {
    symbol: String,
    expiry: String,
    right: OptionRight,
    local_symbol: String,
    strike_value: f64,
}

/// Parse option symbol like "AAPL230120C00150000" (6-char symbol, 6-char expiry YYMMDD, 1-char right, 8-char strike)
fn parse_option_symbol(symbol: &str) -> Option<OptionSymbol> {
    // Pattern: SYMBOL + YYMMDD + C/P + STRIKE (8 digits, could have decimal)
    // Minimum: 6 (symbol) + 6 (date) + 1 (right) + 8 (strike) = 21 chars
    if symbol.len() < 21 {
        return None;
    }

    // Try to match: 6-char symbol, 6-char date, 1-char right (C/P), remainder is strike
    let symbol_part = symbol[..6.min(symbol.len())].trim();
    let remaining = &symbol[6.min(symbol.len())..];

    if remaining.len() < 15 {
        return None;
    }

    let expiry = &remaining[..6];
    let right_char = remaining.chars().nth(6)?;
    let right = IbOptionRight::from_str(&right_char.to_string()).ok()?;

    let strike_str = &remaining[7..];
    if strike_str.len() < 8 {
        return None;
    }

    // Strike is typically 8 digits with possible decimal
    let strike_value = if strike_str.contains('.') {
        strike_str.parse().ok()?
    } else {
        // 8-digit integer strike, divide by 1000 for typical option strikes
        let strike_int: i32 = strike_str.parse().ok()?;
        strike_int as f64 / 1000.0
    };

    Some(OptionSymbol {
        symbol: symbol_part.to_string(),
        expiry: expiry.to_string(),
        right: ib_option_right_to_option_right(right),
        local_symbol: symbol.to_string(),
        strike_value,
    })
}

/// Named option symbol captures for formats like "C OESX 20260213 4775".
struct NamedOptionSymbol {
    trading_class: String,
    expiry: String,
    right: OptionRight,
    strike_value: f64,
}

/// Named futures symbol captures for formats like "ESTX50 FESX 20240315".
struct NamedFuturesSymbol {
    underlying: String,
    trading_class: String,
    expiry: String,
}

fn parse_named_futures_symbol(symbol: &str) -> Option<NamedFuturesSymbol> {
    let parts: Vec<&str> = symbol.split_whitespace().collect();
    if parts.len() != 3 {
        return None;
    }

    let expiry = parts[2];
    if expiry.len() != 8 || !expiry.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }

    Some(NamedFuturesSymbol {
        underlying: parts[0].to_string(),
        trading_class: parts[1].to_string(),
        expiry: expiry.to_string(),
    })
}

fn parse_named_option_symbol(symbol: &str) -> Option<NamedOptionSymbol> {
    let parts: Vec<&str> = symbol.split_whitespace().collect();
    if !(parts.len() == 4 || parts.len() == 5) {
        return None;
    }

    let right = IbOptionRight::from_str(parts[0]).ok()?;

    let expiry = parts[2];
    if expiry.len() != 8 || !expiry.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }

    Some(NamedOptionSymbol {
        trading_class: parts[1].to_string(),
        expiry: expiry.to_string(),
        right: ib_option_right_to_option_right(right),
        strike_value: parts[3].parse::<f64>().ok()?,
    })
}

fn normalize_option_symbol(local_symbol: &str) -> String {
    if local_symbol.len() >= 15 {
        let (root, suffix) = local_symbol.split_at(local_symbol.len() - 15);
        let is_occ_suffix = suffix[..6].chars().all(|c| c.is_ascii_digit())
            && matches!(suffix.chars().nth(6), Some('C' | 'P'))
            && suffix[7..].chars().all(|c| c.is_ascii_digit());

        if !root.is_empty() && root.len() <= 6 && is_occ_suffix {
            return format!("{:<6}{}", root.trim_end(), suffix);
        }
    }

    local_symbol.to_string()
}

fn format_option_strike(strike: f64) -> String {
    if strike.fract() == 0.0 {
        format!("{strike:.0}")
    } else {
        format!("{strike}")
    }
}

fn futures_symbol_from_contract(
    contract: &Contract,
    futures_year_digits: FuturesYearDigits,
) -> anyhow::Result<String> {
    let futures_year_digits = u8::from(futures_year_digits);
    let expiry = contract.last_trade_date_or_contract_month.as_str();
    let year = expiry
        .get(..4)
        .filter(|value| value.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|value| value.parse::<i32>().ok())
        .ok_or_else(|| anyhow::anyhow!("Invalid futures contract month '{expiry}'"))?;

    let (futures_symbol, suffix) = if contract.security_type == SecurityType::FuturesOption {
        contract
            .local_symbol
            .split_once(' ')
            .map(|(symbol, suffix)| (symbol, Some(suffix)))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Invalid futures option local symbol '{}'",
                    contract.local_symbol
                )
            })?
    } else if contract.local_symbol.is_empty() {
        let month = expiry
            .get(4..6)
            .and_then(|value| value.parse::<u8>().ok())
            .and_then(futures_month_code)
            .ok_or_else(|| anyhow::anyhow!("Invalid futures contract month '{expiry}'"))?;

        let formatted =
            format_futures_symbol(contract.symbol.as_str(), month, year, futures_year_digits)
                .ok_or_else(|| {
                    anyhow::anyhow!("Invalid futures year digit count {futures_year_digits}")
                })?;

        return Ok(formatted);
    } else {
        (contract.local_symbol.as_str(), None)
    };

    let parsed = parse_futures_code(futures_symbol)
        .ok_or_else(|| anyhow::anyhow!("Invalid futures local symbol '{futures_symbol}'"))?;
    let year = resolve_futures_year_from_expiry(parsed.year_digits, year)
        .ok_or_else(|| anyhow::anyhow!("Invalid futures year digits '{}'", parsed.year_digits))?;

    let formatted =
        format_futures_symbol(parsed.root, parsed.month_code, year, futures_year_digits)
            .ok_or_else(|| {
                anyhow::anyhow!("Invalid futures year digit count {futures_year_digits}")
            })?;

    Ok(suffix.map_or(formatted.clone(), |suffix| format!("{formatted} {suffix}")))
}

fn futures_contract_from_symbol(
    symbol: &str,
    security_type: SecurityType,
    exchange: &str,
    reference_year: i32,
    currency: Option<&str>,
) -> Option<Contract> {
    let (futures_symbol, suffix) = if security_type == SecurityType::FuturesOption {
        validate_futures_option_symbol(symbol)?;
        let (futures_symbol, suffix) = symbol.split_once(' ')?;
        (futures_symbol, Some(suffix))
    } else {
        (symbol, None)
    };

    let parsed = parse_futures_code(futures_symbol)?;
    let year = resolve_futures_year(parsed.year_digits, reference_year)?;
    let month = futures_month(parsed.month_code)?;

    let currency = currency.unwrap_or_else(|| {
        log::warn!("Falling back to USD for unresolved IB futures contract {symbol} on {exchange}");
        "USD"
    });

    let native = format_futures_symbol(parsed.root, parsed.month_code, year, 1)?;
    let local_symbol = suffix.map_or_else(|| native.clone(), |suffix| format!("{native} {suffix}"));

    let mut contract = Contract {
        local_symbol,
        security_type,
        exchange: Exchange::from(exchange),
        currency: Currency::from(currency),
        ..Default::default()
    };

    if contract.security_type == SecurityType::Future {
        contract.trading_class = parsed.root.to_string();
        contract.last_trade_date_or_contract_month = format!("{year:04}{month:02}");
    }

    Some(contract)
}

fn is_futures_underlying(symbol: &str) -> bool {
    symbol.len() <= 3 && symbol.chars().all(char::is_alphabetic)
}

fn parse_futures_month_and_year(symbol: &str) -> Option<(usize, char, String)> {
    let parsed = parse_futures_code(symbol)?;
    Some((
        parsed.root.len(),
        parsed.month_code,
        parsed.year_digits.to_string(),
    ))
}

fn validate_futures_option_symbol(symbol: &str) -> Option<()> {
    let (futures_symbol, rest) = symbol.split_once(' ')?;
    parse_futures_month_and_year(futures_symbol)?;

    let right_char = rest.chars().next()?;
    IbOptionRight::from_str(&right_char.to_string()).ok()?;

    let strike_str = &rest[1..];
    strike_str.parse::<f64>().ok()?;

    Some(())
}

#[cfg(test)]
mod tests {
    use ibapi::contracts::{Contract, Currency, Exchange, OptionRight, SecurityType, Symbol};
    use nautilus_model::identifiers::{
        InstrumentId, Symbol as NautilusSymbol, Venue, futures::FuturesYearDigits,
    };
    use rstest::rstest;

    use super::{
        Symbology, exchange_to_mic_venue, instrument_id_to_contract,
        possible_exchanges_for_instrument, possible_exchanges_for_venue, symbol_mic_venue,
    };
    use crate::config::SymbologyMethod;

    #[rstest]
    fn test_ib_contract_to_instrument_id_simplified_normalizes_occ_option_root() {
        let contract = Contract {
            symbol: Symbol::from("SPXW"),
            security_type: SecurityType::Option,
            exchange: Exchange::from("SMART"),
            currency: Currency::from("USD"),
            local_symbol: "SPXW260313P06630000".to_string(),
            last_trade_date_or_contract_month: "260313".to_string(),
            right: Some(OptionRight::Put),
            strike: 6630.0,
            ..Default::default()
        };

        let instrument_id = Symbology::new(SymbologyMethod::Simplified)
            .instrument_id(&contract, None)
            .unwrap();

        assert_eq!(
            instrument_id,
            InstrumentId::from("SPXW  260313P06630000.SMART")
        );
    }

    #[rstest]
    fn test_ib_contract_to_instrument_id_simplified_formats_named_option_without_local_symbol() {
        let contract = Contract {
            symbol: Symbol::from("OESX"),
            security_type: SecurityType::Option,
            exchange: Exchange::from("EUREX"),
            currency: Currency::from("EUR"),
            trading_class: "OESX".to_string(),
            local_symbol: String::new(),
            last_trade_date_or_contract_month: "20260213".to_string(),
            right: Some(OptionRight::Call),
            strike: 4775.0,
            ..Default::default()
        };

        let instrument_id = Symbology::new(SymbologyMethod::Simplified)
            .instrument_id(&contract, None)
            .unwrap();

        assert_eq!(
            instrument_id,
            InstrumentId::from("C OESX 20260213 4775.EUREX")
        );
    }

    #[rstest]
    fn test_ib_contract_to_instrument_id_simplified_preserves_fop_spacing() {
        let contract = Contract {
            symbol: Symbol::from("EX2"),
            security_type: SecurityType::FuturesOption,
            exchange: Exchange::from("NYBOT"),
            currency: Currency::from("USD"),
            local_symbol: "EX2G3 P4080".to_string(),
            ..Default::default()
        };

        let instrument_id = Symbology::new(SymbologyMethod::Simplified)
            .instrument_id(&contract, None)
            .unwrap();

        assert_eq!(instrument_id, InstrumentId::from("EX2G3 P4080.NYBOT"));
    }

    #[rstest]
    #[case(SecurityType::Future, "ESZ6", "ESZ6.XCME")]
    #[case(SecurityType::FuturesOption, "ESZ6 P5000", "ESZ6 P5000.XCME")]
    fn test_ib_contract_to_instrument_id_keeps_the_local_symbol_year(
        #[case] security_type: SecurityType,
        #[case] local_symbol: &str,
        #[case] expected: &str,
    ) {
        let contract = Contract {
            symbol: Symbol::from("ES"),
            security_type,
            exchange: Exchange::from("CME"),
            currency: Currency::from("USD"),
            local_symbol: local_symbol.to_string(),
            last_trade_date_or_contract_month: "202612".to_string(),
            ..Default::default()
        };

        let instrument_id = Symbology::new(SymbologyMethod::Simplified)
            .with_futures_year_digits(FuturesYearDigits::One)
            .instrument_id(&contract, Some(Venue::from("XCME")))
            .unwrap();

        assert_eq!(instrument_id, InstrumentId::from(expected));
    }

    #[rstest]
    #[case(SecurityType::Future, "CLF6", "20251219", "CLF6.XNYM")]
    #[case(SecurityType::Future, "ESZ6", "20261218", "ESZ6.XNYM")]
    #[case(
        SecurityType::FuturesOption,
        "CLF6 P7000",
        "20251216",
        "CLF6 P7000.XNYM"
    )]
    fn test_local_symbol_year_is_not_rewritten_from_last_trade_date(
        #[case] security_type: SecurityType,
        #[case] local_symbol: &str,
        #[case] last_trade_date: &str,
        #[case] expected: &str,
    ) {
        let contract = Contract {
            symbol: Symbol::from("CL"),
            security_type,
            exchange: Exchange::from("NYMEX"),
            currency: Currency::from("USD"),
            local_symbol: local_symbol.to_string(),
            last_trade_date_or_contract_month: last_trade_date.to_string(),
            ..Default::default()
        };

        let instrument_id = Symbology::new(SymbologyMethod::Simplified)
            .with_futures_year_digits(FuturesYearDigits::One)
            .instrument_id(&contract, Some(Venue::from("XNYM")))
            .unwrap();

        assert_eq!(instrument_id, InstrumentId::from(expected));
    }

    #[rstest]
    fn test_non_grammar_local_symbol_is_emitted_verbatim() {
        let contract = Contract {
            symbol: Symbol::from("ZC"),
            security_type: SecurityType::Future,
            exchange: Exchange::from("CBOT"),
            currency: Currency::from("USD"),
            local_symbol: "ZC   DEC 26".to_string(),
            last_trade_date_or_contract_month: "20261214".to_string(),
            ..Default::default()
        };

        let simplified = Symbology::new(SymbologyMethod::Simplified)
            .instrument_id(&contract, Some(Venue::from("XCBT")))
            .unwrap();
        let raw = Symbology::new(SymbologyMethod::Raw)
            .instrument_id(&contract, Some(Venue::from("XCBT")))
            .unwrap();

        assert_eq!(simplified, InstrumentId::from("ZC   DEC 26.XCBT"));
        assert_eq!(raw, InstrumentId::from("ZC   DEC 26=FUT.XCBT"));
    }

    #[rstest]
    fn test_fop_without_local_symbol_falls_back_to_contract_fields() {
        let contract = Contract {
            symbol: Symbol::from("ES"),
            security_type: SecurityType::FuturesOption,
            exchange: Exchange::from("CME"),
            currency: Currency::from("USD"),
            local_symbol: String::new(),
            last_trade_date_or_contract_month: "20261218".to_string(),
            right: Some(OptionRight::Put),
            strike: 5000.0,
            ..Default::default()
        };

        let instrument_id = Symbology::new(SymbologyMethod::Simplified)
            .instrument_id(&contract, Some(Venue::from("XCME")))
            .unwrap();

        assert_eq!(instrument_id, InstrumentId::from("ES20261218 P5000.XCME"));
    }

    #[rstest]
    #[case("ESZ6", SecurityType::Future)]
    #[case("ESZ26", SecurityType::Future)]
    #[case("ESZ2026", SecurityType::Future)]
    #[case("ESZ26 P5000", SecurityType::FuturesOption)]
    fn test_futures_id_keeps_its_symbol_as_the_contract_local_symbol_outbound(
        #[case] symbol: &str,
        #[case] security_type: SecurityType,
    ) {
        let instrument_id = InstrumentId::new(NautilusSymbol::from(symbol), Venue::from("XCME"));

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .with_futures_year_digits(FuturesYearDigits::One)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, security_type);
        assert_eq!(contract.local_symbol.as_str(), symbol);
        assert_eq!(contract.exchange.as_str(), "CME");
        assert_eq!(contract.currency.as_str(), "USD");
        assert!(contract.symbol.as_str().is_empty());
        assert!(contract.trading_class.is_empty());
        assert!(contract.last_trade_date_or_contract_month.is_empty());
        assert_eq!(contract.right, None);
        assert_eq!(contract.strike, 0.0);
    }

    #[rstest]
    fn test_instrument_id_to_ib_contract_parses_named_option_symbol() {
        let instrument_id = InstrumentId::from("C OESX 20260213 4775.EUREX");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, SecurityType::Option);
        assert_eq!(contract.exchange.as_str(), "EUREX");
        assert_eq!(contract.symbol.as_str(), "OESX");
        assert_eq!(contract.trading_class.as_str(), "OESX");
        assert_eq!(
            contract.last_trade_date_or_contract_month.as_str(),
            "20260213"
        );
        assert_eq!(contract.right.map(|right| right.as_str()), Some("C"));
        assert_eq!(contract.strike, 4775.0);
    }

    #[rstest]
    #[case::smart("AAPL  230217P00155000", "SMART")]
    #[case::cboe("SPX   261218C07000000", "CBOE")]
    #[case::cboe_mic("SPXW  261216C07100000", "XCBO")]
    #[case::nasdaq_mic("IBIT  261209C00023000", "XNAS")]
    fn test_instrument_id_to_ib_contract_requests_occ_option_by_local_symbol(
        #[case] symbol: &str,
        #[case] venue: &str,
    ) {
        let instrument_id = InstrumentId::new(NautilusSymbol::from(symbol), Venue::from(venue));

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(
            contract,
            Contract {
                security_type: SecurityType::Option,
                exchange: Exchange::from("SMART"),
                currency: Currency::from("USD"),
                local_symbol: symbol.to_string(),
                ..Default::default()
            }
        );
        assert_eq!(
            possible_exchanges_for_instrument(&instrument_id),
            vec!["SMART".to_string()]
        );
    }

    #[rstest]
    #[case::futures_option("VY1Z26 C1180", "XCBT", "CBOT")]
    #[case::stock("AAPL", "XNAS", "NASDAQ")]
    fn test_possible_exchanges_for_instrument_follow_the_venue_when_not_occ(
        #[case] symbol: &str,
        #[case] venue: &str,
        #[case] exchange: &str,
    ) {
        let instrument_id = InstrumentId::new(NautilusSymbol::from(symbol), Venue::from(venue));

        assert_eq!(
            possible_exchanges_for_instrument(&instrument_id),
            vec![exchange.to_string()]
        );
    }

    #[rstest]
    #[case("OPRA", &["SMART"])]
    #[case("XCEC", &["COMEX"])]
    #[case("GLBX", &["CBOT", "CME", "NYBOT", "NYMEX"])]
    fn test_possible_exchanges_for_venue(#[case] venue: &str, #[case] expected: &[&str]) {
        assert_eq!(possible_exchanges_for_venue(venue), expected);
    }

    #[rstest]
    fn test_opra_occ_option_default_contract_routes_to_smart() {
        let instrument_id = InstrumentId::from("SPY   240319P00511000.OPRA");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, SecurityType::Option);
        assert_eq!(contract.exchange.as_str(), "SMART");
        assert!(contract.symbol.as_str().is_empty());
        assert_eq!(contract.currency.as_str(), "USD");
        assert_eq!(contract.local_symbol.as_str(), "SPY   240319P00511000");
        assert!(contract.last_trade_date_or_contract_month.is_empty());
        assert!(contract.right.is_none());
        assert_eq!(contract.strike, 0.0);
    }

    #[rstest]
    fn test_opra_occ_option_qualification_contract_uses_opt_smart() {
        let instrument_id = InstrumentId::from("SPY   240319P00511000.OPRA");
        let exchanges = possible_exchanges_for_venue(instrument_id.venue.as_str());

        assert_eq!(exchanges, vec!["SMART".to_string()]);

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(instrument_id, exchanges.first().map(String::as_str))
            .unwrap();

        assert_eq!(contract.security_type, SecurityType::Option);
        assert_eq!(contract.exchange.as_str(), "SMART");
        assert!(contract.symbol.as_str().is_empty());
        assert_eq!(contract.currency.as_str(), "USD");
        assert_eq!(contract.local_symbol.as_str(), "SPY   240319P00511000");
        assert!(contract.last_trade_date_or_contract_month.is_empty());
        assert!(contract.right.is_none());
        assert_eq!(contract.strike, 0.0);
    }

    #[rstest]
    fn test_opra_raw_option_default_contract_routes_to_smart() {
        let instrument_id = InstrumentId::from("SPY   240319P00511000=OPT.OPRA");

        let contract = Symbology::new(SymbologyMethod::Raw)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, SecurityType::Option);
        assert_eq!(contract.exchange.as_str(), "SMART");
        assert_eq!(contract.local_symbol.as_str(), "SPY   240319P00511000");
    }

    #[rstest]
    #[case::cboe_mic("SPXW  261216C07100000.XCBO")]
    #[case::nasdaq_mic("IBIT  261209C00023000.XNAS")]
    fn test_occ_option_respects_exchange_override(#[case] value: &str) {
        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(InstrumentId::from(value), Some("CBOE"))
            .unwrap();

        assert_eq!(contract.security_type, SecurityType::Option);
        assert_eq!(contract.exchange.as_str(), "CBOE");
    }

    #[rstest]
    #[case("SPY   240319P00511000.OPRA")]
    #[case("SPY   240319P00511000=OPT.OPRA")]
    fn test_opra_option_respects_exchange_override(#[case] value: &str) {
        let instrument_id = InstrumentId::from(value);

        let method = if value.contains("=OPT") {
            SymbologyMethod::Raw
        } else {
            SymbologyMethod::Simplified
        };

        let contract = Symbology::new(method)
            .contract(instrument_id, Some("CBOE"))
            .unwrap();

        assert_eq!(contract.security_type, SecurityType::Option);
        assert_eq!(contract.exchange.as_str(), "CBOE");
    }

    #[rstest]
    #[case("AAPL.OPRA")]
    #[case("SPY   abcdefP00511000.OPRA")]
    #[case("P SPY 20240319 511.OPRA")]
    fn test_invalid_opra_occ_option_returns_error(#[case] value: &str) {
        let instrument_id = InstrumentId::from(value);

        let result = Symbology::new(SymbologyMethod::Simplified).contract(instrument_id, None);

        assert!(result.is_err());
    }

    #[rstest]
    #[case("SMART", None)]
    #[case("COMEX", Some("XCEC"))]
    #[case("CME", Some("XCME"))]
    #[case("CBOT", Some("XCBT"))]
    #[case("NYMEX", Some("XNYM"))]
    fn test_exchange_to_mic_venue(#[case] exchange: &str, #[case] expected: Option<&str>) {
        assert_eq!(exchange_to_mic_venue(exchange).as_deref(), expected);
    }

    #[rstest]
    fn test_overlapping_symbol_prefixes_resolve_to_the_longest_match() {
        let contract = Contract {
            symbol: Symbol::from("SPYG"),
            security_type: SecurityType::Stock,
            ..Default::default()
        };

        // Repeat with independently seeded maps to catch first-match lookup
        for _ in 0..64 {
            let overrides = std::collections::HashMap::from([
                ("SP".to_string(), "XNYS".to_string()),
                ("SPY".to_string(), "ARCX".to_string()),
                ("S".to_string(), "XNAS".to_string()),
            ]);

            assert_eq!(
                symbol_mic_venue(&contract, &overrides).as_deref(),
                Some("ARCX")
            );
        }
    }

    #[rstest]
    fn test_instrument_id_to_ib_contract_parses_named_futures_symbol() {
        let instrument_id = InstrumentId::from("ESTX50 FESX 20240315.EUREX");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, SecurityType::Future);
        assert_eq!(contract.exchange.as_str(), "EUREX");
        assert_eq!(contract.symbol.as_str(), "ESTX50");
        assert_eq!(contract.trading_class.as_str(), "FESX");
        assert_eq!(
            contract.last_trade_date_or_contract_month.as_str(),
            "20240315"
        );
    }

    #[rstest]
    fn test_instrument_id_to_ib_contract_maps_xcbt_to_cbot_exchange() {
        let instrument_id = InstrumentId::from("YMM6.XCBT");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .with_futures_year_digits(FuturesYearDigits::One)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, SecurityType::Future);
        assert_eq!(contract.exchange.as_str(), "CBOT");
        assert_eq!(contract.local_symbol.as_str(), "YMM6");
        assert!(contract.symbol.as_str().is_empty());
        assert!(contract.last_trade_date_or_contract_month.is_empty());
    }

    #[rstest]
    fn test_instrument_id_to_ib_contract_maps_mic_future_to_member_exchange() {
        let instrument_id = InstrumentId::from("OESXH6.XEUR");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .with_futures_year_digits(FuturesYearDigits::One)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, SecurityType::Future);
        assert_eq!(contract.exchange.as_str(), "DTB");
        assert_eq!(contract.local_symbol.as_str(), "OESXH6");
        assert!(contract.symbol.as_str().is_empty());
        assert!(contract.last_trade_date_or_contract_month.is_empty());
    }

    #[rstest]
    fn test_instrument_id_to_ib_contract_parses_futures_option_with_month_code_in_symbol() {
        let instrument_id = InstrumentId::from("YMM6 C45000.XCBT");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .with_futures_year_digits(FuturesYearDigits::One)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, SecurityType::FuturesOption);
        assert_eq!(contract.exchange.as_str(), "CBOT");
        assert_eq!(contract.local_symbol.as_str(), "YMM6 C45000");
        assert!(contract.symbol.as_str().is_empty());
        assert!(contract.last_trade_date_or_contract_month.is_empty());
        assert_eq!(contract.right, None);
        assert_eq!(contract.strike, 0.0);
    }

    #[rstest]
    fn test_instrument_id_to_ib_contract_parses_ibcfd_cash_symbol() {
        let instrument_id = InstrumentId::from("EUR/USD.IBCFD");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, SecurityType::CFD);
        assert_eq!(contract.exchange.as_str(), "SMART");
        assert_eq!(contract.symbol.as_str(), "EUR");
        assert_eq!(contract.currency.as_str(), "USD");
        assert_eq!(contract.local_symbol.as_str(), "EUR.USD");
    }

    #[rstest]
    #[case::default_routing(None, "")]
    #[case::provider_routing(Some("SMART"), "")]
    #[case::explicit_listing(Some("ARCA"), "ARCA")]
    fn test_plain_symbol_on_smart_builds_a_stock(
        #[case] exchange: Option<&str>,
        #[case] primary_exchange: &str,
    ) {
        let instrument_id = InstrumentId::from("SPY.SMART");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(instrument_id, exchange)
            .unwrap();

        assert_eq!(contract.security_type, SecurityType::Stock);
        assert_eq!(contract.symbol.as_str(), "SPY");
        assert_eq!(contract.exchange.as_str(), "SMART");
        assert_eq!(contract.primary_exchange.as_str(), primary_exchange);
        assert_eq!(contract.currency.as_str(), "");
        assert_eq!(contract.local_symbol, "");
    }

    #[rstest]
    #[case(
        SymbologyMethod::Simplified,
        SecurityType::CFD,
        "IBDE30",
        "EUR",
        "IBDE30.IBCFD"
    )]
    #[case(
        SymbologyMethod::Raw,
        SecurityType::CFD,
        "IBDE30",
        "EUR",
        "IBDE30=CFD.IBCFD"
    )]
    #[case(
        SymbologyMethod::Simplified,
        SecurityType::Commodity,
        "XAUUSD",
        "GBP",
        "XAUUSD.IBCMDTY"
    )]
    #[case(
        SymbologyMethod::Raw,
        SecurityType::Commodity,
        "XAUUSD",
        "GBP",
        "XAUUSD=CMDTY.IBCMDTY"
    )]
    fn test_non_cash_pseudo_venue_round_trip_defers_currency_to_contract_details(
        #[case] method: SymbologyMethod,
        #[case] security_type: SecurityType,
        #[case] symbol: &str,
        #[case] currency: &str,
        #[case] expected_instrument_id: &str,
    ) {
        let contract = Contract {
            symbol: Symbol::from(symbol),
            security_type: security_type.clone(),
            exchange: Exchange::from("SMART"),
            currency: Currency::from(currency),
            local_symbol: symbol.to_string(),
            ..Default::default()
        };

        let symbology = Symbology::new(method);

        let instrument_id = symbology.instrument_id(&contract, None).unwrap();
        let unresolved = symbology.contract(instrument_id, None).unwrap();
        let round_trip_id = symbology.instrument_id(&unresolved, None).unwrap();

        assert_eq!(instrument_id, InstrumentId::from(expected_instrument_id));
        assert_eq!(unresolved.security_type, security_type);
        assert_eq!(unresolved.exchange.as_str(), "SMART");
        assert!(unresolved.currency.as_str().is_empty());
        assert_eq!(round_trip_id, instrument_id);
    }

    #[rstest]
    fn test_instrument_id_to_ib_contract_parses_long_crypto_symbol() {
        let instrument_id = InstrumentId::from("DOGE/USD.PAXOS");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, SecurityType::Crypto);
        assert_eq!(contract.exchange.as_str(), "PAXOS");
        assert_eq!(contract.symbol.as_str(), "DOGE");
        assert_eq!(contract.currency.as_str(), "USD");
        assert_eq!(contract.local_symbol.as_str(), "DOGE.USD");
    }

    #[rstest]
    fn test_instrument_id_to_ib_contract_parses_zerohash_crypto_symbol() {
        // ZEROHASH is one of IB's crypto venues (alongside PAXOS).
        let instrument_id = InstrumentId::from("BTC/USD.ZEROHASH");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, SecurityType::Crypto);
        assert_eq!(contract.exchange.as_str(), "ZEROHASH");
        assert_eq!(contract.symbol.as_str(), "BTC");
        assert_eq!(contract.currency.as_str(), "USD");
        assert_eq!(contract.local_symbol.as_str(), "BTC.USD");
    }

    #[rstest]
    fn test_ib_contract_to_instrument_id_simplified_derives_zerohash_crypto_venue() {
        // Contract -> InstrumentId derives the venue from the ZEROHASH exchange.
        let contract = Contract {
            symbol: Symbol::from("BTC"),
            security_type: SecurityType::Crypto,
            exchange: Exchange::from("ZEROHASH"),
            currency: Currency::from("USD"),
            local_symbol: "BTC.USD".to_string(),
            ..Default::default()
        };

        let instrument_id = Symbology::new(SymbologyMethod::Simplified)
            .instrument_id(&contract, None)
            .unwrap();

        assert_eq!(instrument_id, InstrumentId::from("BTC/USD.ZEROHASH"));
    }

    #[rstest]
    fn test_ib_contract_to_instrument_id_simplified_falls_back_to_paxos_crypto_venue() {
        // Contract -> InstrumentId falls back to PAXOS when no exchange is set,
        // preserving backwards compatibility.
        let contract = Contract {
            symbol: Symbol::from("DOGE"),
            security_type: SecurityType::Crypto,
            currency: Currency::from("USD"),
            local_symbol: "DOGE.USD".to_string(),
            ..Default::default()
        };

        let instrument_id = Symbology::new(SymbologyMethod::Simplified)
            .instrument_id(&contract, None)
            .unwrap();

        assert_eq!(instrument_id, InstrumentId::from("DOGE/USD.PAXOS"));
    }

    #[rstest]
    fn test_instrument_id_to_ib_contract_parses_paxos_crypto_symbol() {
        // PAXOS remains a live IB crypto venue alongside ZEROHASH.
        let instrument_id = InstrumentId::from("BTC/USD.PAXOS");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, SecurityType::Crypto);
        assert_eq!(contract.exchange.as_str(), "PAXOS");
        assert_eq!(contract.symbol.as_str(), "BTC");
        assert_eq!(contract.currency.as_str(), "USD");
        assert_eq!(contract.local_symbol.as_str(), "BTC.USD");
    }

    #[rstest]
    fn test_ib_contract_to_instrument_id_simplified_derives_paxos_crypto_venue() {
        // A PAXOS contract derives the PAXOS venue from its exchange (not via the
        // fallback), proving both venues are honored when explicitly set.
        let contract = Contract {
            symbol: Symbol::from("BTC"),
            security_type: SecurityType::Crypto,
            exchange: Exchange::from("PAXOS"),
            currency: Currency::from("USD"),
            local_symbol: "BTC.USD".to_string(),
            ..Default::default()
        };

        let instrument_id = Symbology::new(SymbologyMethod::Simplified)
            .instrument_id(&contract, None)
            .unwrap();

        assert_eq!(instrument_id, InstrumentId::from("BTC/USD.PAXOS"));
    }

    #[rstest]
    fn test_instrument_id_to_ib_contract_uses_contfut_for_underlying() {
        let instrument_id = InstrumentId::from("ES.XCME");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, SecurityType::ContinuousFuture);
        assert_eq!(contract.exchange.as_str(), "CME");
        assert_eq!(contract.symbol.as_str(), "ES");
    }

    #[rstest]
    #[case::listing("AAPL=STK.NASDAQ", "AAPL", "NASDAQ")]
    #[case::smart("SPY=STK.SMART", "SPY", "")]
    fn test_instrument_id_to_ib_contract_parses_raw_stock_symbol(
        #[case] instrument_id: &str,
        #[case] local_symbol: &str,
        #[case] primary_exchange: &str,
    ) {
        let instrument_id = InstrumentId::from(instrument_id);

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, SecurityType::Stock);
        assert_eq!(contract.exchange.as_str(), "SMART");
        assert_eq!(contract.primary_exchange.as_str(), primary_exchange);
        assert_eq!(contract.local_symbol, local_symbol);
        assert!(contract.symbol.as_str().is_empty());
    }

    #[rstest]
    fn test_instrument_id_to_ib_contract_parses_raw_forex_symbol() {
        let instrument_id = InstrumentId::from("EUR.USD=CASH.IDEALPRO");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, SecurityType::ForexPair);
        assert_eq!(contract.exchange.as_str(), "IDEALPRO");
        assert_eq!(contract.local_symbol.as_str(), "EUR.USD");
        assert!(contract.symbol.as_str().is_empty());
    }

    #[rstest]
    fn test_instrument_id_to_ib_contract_raw_respects_exchange_override() {
        let instrument_id = InstrumentId::from("YMM6=FUT.XCBT");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .with_futures_year_digits(FuturesYearDigits::One)
            .contract(instrument_id, Some("CBOT"))
            .unwrap();

        assert_eq!(contract.security_type, SecurityType::Future);
        assert_eq!(contract.exchange.as_str(), "CBOT");
        assert_eq!(contract.local_symbol.as_str(), "YMM6");
        assert!(contract.symbol.as_str().is_empty());
        assert!(contract.last_trade_date_or_contract_month.is_empty());
    }

    fn share_class_stock() -> Contract {
        Contract {
            symbol: Symbol::from("BRK B"),
            security_type: SecurityType::Stock,
            exchange: Exchange::from("SMART"),
            primary_exchange: Exchange::from("NYSE"),
            currency: Currency::from("USD"),
            local_symbol: "BRK B".to_string(),
            ..Default::default()
        }
    }

    #[rstest]
    #[case(true, "BRK B.NYSE")]
    #[case(false, "BRK-B.NYSE")]
    fn test_ib_contract_to_instrument_id_simplified_names_share_class(
        #[case] share_class_space: bool,
        #[case] expected: &str,
    ) {
        let instrument_id = Symbology::new(SymbologyMethod::Simplified)
            .with_share_class_space(share_class_space)
            .instrument_id(&share_class_stock(), Some(Venue::from("NYSE")))
            .unwrap();

        assert_eq!(instrument_id, InstrumentId::from(expected));
    }

    #[rstest]
    #[case("BRK B.NYSE")]
    #[case("BRK-B.NYSE")]
    fn test_instrument_id_to_ib_contract_simplified_spells_share_class_with_space(
        #[case] instrument_id: &str,
    ) {
        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(InstrumentId::from(instrument_id), Some("NYSE"))
            .unwrap();

        assert_eq!(contract.security_type, SecurityType::Stock);
        assert_eq!(contract.symbol.as_str(), "BRK B");
        assert_eq!(contract.primary_exchange.as_str(), "NYSE");
    }

    #[rstest]
    fn test_instrument_id_to_ib_contract_default_stock_omits_local_symbol_and_currency() {
        let instrument_id = InstrumentId::from("IUSA.IBIS");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(instrument_id, Some("IBIS"))
            .unwrap();

        assert_eq!(contract.security_type, SecurityType::Stock);
        assert_eq!(contract.symbol.as_str(), "IUSA");
        assert_eq!(contract.exchange.as_str(), "SMART");
        assert_eq!(contract.primary_exchange.as_str(), "IBIS");
        assert!(contract.currency.as_str().is_empty());
        assert!(contract.local_symbol.is_empty());
    }

    #[rstest]
    #[case("ESZ6", "20261218", "ESZ26.XCME")]
    #[case("ESZ9", "20291221", "ESZ29.XCME")]
    #[case("ESH0", "20200320", "ESH20.XCME")]
    #[case("ESH0", "20300315", "ESH30.XCME")]
    #[case("CLF6", "20251219", "CLF26.XCME")]
    #[case("CLF0", "20291219", "CLF30.XCME")]
    #[case("SR3Z6", "20270316", "SR3Z26.XCME")]
    #[case("SR3Z9", "20300319", "SR3Z29.XCME")]
    fn test_default_futures_year_matches_definition(
        #[case] symbol: &str,
        #[case] expiry: &str,
        #[case] expected: InstrumentId,
    ) {
        let contract = Contract {
            symbol: Symbol::from("ROOT"),
            security_type: SecurityType::Future,
            local_symbol: symbol.to_string(),
            last_trade_date_or_contract_month: expiry.to_string(),
            ..Default::default()
        };

        let id = Symbology::new(SymbologyMethod::Simplified)
            .instrument_id(&contract, Some(Venue::from("XCME")))
            .unwrap();
        assert_eq!(id, expected);
    }

    #[rstest]
    #[case(SymbologyMethod::Simplified, "CLF30.XNYM")]
    #[case(SymbologyMethod::Raw, "CLF30=FUT.XNYM")]
    fn test_two_digit_futures_request_uses_root_and_contract_month(
        #[case] method: SymbologyMethod,
        #[case] instrument_id: InstrumentId,
    ) {
        let contract = instrument_id_to_contract(
            instrument_id,
            Some("NYMEX"),
            FuturesYearDigits::Two,
            2029,
            Some("USD"),
        );
        assert_eq!(contract.symbol.as_str(), "");
        assert_eq!(contract.trading_class, "CL");
        assert_eq!(contract.security_type, SecurityType::Future);
        assert_eq!(contract.exchange.as_str(), "NYMEX");
        assert_eq!(contract.currency.as_str(), "USD");
        assert_eq!(contract.last_trade_date_or_contract_month, "203001");
        assert_eq!(contract.local_symbol, "CLF0");
        assert_eq!(contract.right, None);
        assert_eq!(contract.strike, 0.0);

        let inbound = Symbology::new(method)
            .instrument_id(
                &Contract {
                    local_symbol: "CLF0".to_string(),
                    last_trade_date_or_contract_month: "20291219".to_string(),
                    ..contract
                },
                Some(Venue::from("XNYM")),
            )
            .unwrap();

        assert_eq!(inbound, instrument_id);
    }

    #[rstest]
    #[case("6EH26.XCME", "6EH6", "6E", SecurityType::Future, "202603", None, 0.0)]
    #[case(
        "VXH26=FUT.CFE",
        "VXH6",
        "VX",
        SecurityType::Future,
        "202603",
        None,
        0.0
    )]
    #[case(
        "EW1F26 P5000.XCME",
        "EW1F6 P5000",
        "",
        SecurityType::FuturesOption,
        "",
        None,
        0.0
    )]
    fn test_two_digit_lookup_preserves_native_symbols(
        #[case] id: InstrumentId,
        #[case] native: &str,
        #[case] trading_class: &str,
        #[case] kind: SecurityType,
        #[case] month: &str,
        #[case] right: Option<OptionRight>,
        #[case] strike: f64,
    ) {
        let contract =
            instrument_id_to_contract(id, Some("CME"), FuturesYearDigits::Two, 2026, Some("USD"));
        assert_eq!(contract.symbol.as_str(), "");
        assert_eq!(contract.local_symbol, native);
        assert_eq!(contract.trading_class, trading_class);
        assert_eq!(contract.security_type, kind);
        assert_eq!(contract.exchange.as_str(), "CME");
        assert_eq!(contract.currency.as_str(), "USD");
        assert_eq!(contract.last_trade_date_or_contract_month, month);
        assert_eq!(contract.right, right);
        assert_eq!(contract.strike, strike);
    }
}
