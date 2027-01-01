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

//! Symbology for converting between Interactive Brokers contracts and Nautilus identifiers.

use std::{collections::HashMap, str::FromStr, sync::LazyLock};

use anyhow::Context;
use ibapi::contracts::{
    Contract, ContractMonth, Currency, Exchange, ExpirationDate, Expiry, OptionRight, SecurityType,
    Symbol,
};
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
        let security_type = contract.security_type.as_ref().with_context(|| {
            format!(
                "IB reported no security type for contract {}",
                contract.contract_id
            )
        })?;

        if *security_type == SecurityType::Stock {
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

        anyhow::ensure!(
            instrument_id.venue.as_str() != SMART_ROUTER
                || (venue.is_some()
                    && *security_type == SecurityType::Option
                    && is_canonical_occ_option_symbol(instrument_id.symbol.as_str())),
            "IB {} contract {} ({}) names no listing exchange, and SMART is the order router, \
             not a venue",
            security_type,
            contract.contract_id,
            contract.symbol.as_str(),
        );

        Ok(InstrumentId::new(
            instrument_id.symbol,
            exchange_venue(instrument_id.venue.as_str()),
        ))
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
        if instrument_id.venue.as_str() == OPRA_VENUE {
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
        let contract = instrument_id_to_contract(
            instrument_id,
            exchange,
            self.futures_year_digits,
            reference_year,
            currency,
        );

        anyhow::ensure!(
            instrument_id.venue.as_str() != SMART_ROUTER
                || is_canonical_occ_option_symbol(instrument_id.symbol.as_str()),
            "Invalid instrument ID {instrument_id}: SMART is the Interactive Brokers order router, not a venue. \
             Use the market: the MIC of a stock's primary exchange, such as AAPL.XNAS, or its IB \
             code, such as AAPL.NASDAQ; OPRA for a US option, such as \
             AAPL  261218C00350000.OPRA; the listing exchange for other contracts. These route orders \
             by SMART where IB offers it. A venue of another exchange routes orders to that exchange, \
             and the `exchange` order parameter overrides routing per order"
        );

        Ok(contract)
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
/// - STK: "AAPL" on SMART with primary exchange NASDAQ -> "AAPL.NASDAQ"
/// - CASH: "EUR.USD" -> "EUR/USD.IDEALPRO"
/// - FUT: "ESM23" -> "ESM23.GLOBEX"
/// - OPT: "AAPL  230120C00150000" on SMART in USD -> "AAPL  230120C00150000.OPRA"
/// - IND: "SPX" on CBOE -> "^SPX.CBOE"
fn contract_to_instrument_id_simplified(
    contract: &Contract,
    venue: Option<Venue>,
    futures_year_digits: FuturesYearDigits,
    share_class_space: bool,
) -> InstrumentId {
    let venue = venue.unwrap_or_else(|| {
        // For Index and Future, use contract exchange when set (e.g. ESTX50 -> EUREX, FESX -> EUREX).
        match contract.security_type {
            Some(SecurityType::Future) => {
                if !contract.exchange.as_str().is_empty() && contract.exchange.as_str() != "SMART" {
                    Venue::from(contract.exchange.as_str())
                } else {
                    Venue::from("GLOBEX")
                }
            }
            Some(SecurityType::ForexPair) => Venue::from("IDEALPRO"),
            Some(SecurityType::Crypto) => derive_crypto_venue(contract),
            Some(SecurityType::CFD) => Venue::from("IBCFD"),
            Some(SecurityType::Commodity) => Venue::from("IBCMDTY"),
            _ => listing_venue(contract),
        }
    });

    let symbol = match contract.security_type {
        Some(SecurityType::Stock) => {
            // STK: Use localSymbol, keeping a share-class space (BRK B) unless configured to
            // use a hyphen (BRK-B); fallback to symbol. KRX and TSEJ local symbols add a market
            // suffix to the stock code (005930.KS, 247540.KQ, 7203.T), which IB does not accept
            // as the symbol
            let market_suffix = contract
                .local_symbol
                .strip_prefix(contract.symbol.as_str())
                .is_some_and(|suffix| matches!(suffix, ".KS" | ".KQ" | ".T"));
            let symbol_str = if contract.local_symbol.is_empty() || market_suffix {
                contract.symbol.as_str().to_string()
            } else if share_class_space {
                contract.local_symbol.as_str().to_string()
            } else {
                contract.local_symbol.as_str().replace(' ', "-")
            };

            NautilusSymbol::from(symbol_str.as_str())
        }
        Some(SecurityType::Index) => {
            // IND: Prefix with ^
            let base = if contract.local_symbol.is_empty() {
                contract.symbol.as_str()
            } else {
                contract.local_symbol.as_str()
            };

            NautilusSymbol::from(format!("^{base}").as_str())
        }
        Some(SecurityType::Option) => {
            // OPT: Preserve OCC 6-character root padding when present.
            let symbol_str = if contract.local_symbol.is_empty() {
                format!(
                    "{} {} {} {}",
                    contract.right.map_or("", |right| right.as_str()),
                    contract.trading_class.as_str(),
                    expiry_text(&contract.last_trade_date_or_contract_month),
                    format_option_strike(contract.strike.unwrap_or_default()),
                )
            } else {
                normalize_option_symbol(contract.local_symbol.as_str())
            };

            NautilusSymbol::from(symbol_str.as_str())
        }
        Some(SecurityType::ForexPair | SecurityType::Crypto) => {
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
        Some(SecurityType::Future) => {
            if futures_year_digits == FuturesYearDigits::Two {
                match futures_symbol_from_contract(contract, futures_year_digits) {
                    Ok(symbol) => {
                        return InstrumentId::new(NautilusSymbol::from(symbol), venue);
                    }
                    Err(e) => log::warn!(
                        "Falling back to legacy futures symbol for local symbol '{}': {e}",
                        contract.local_symbol
                    ),
                }
            }

            // FUT: Use localSymbol if available; else symbol + trading_class + expiry (e.g. ESTX50 FESX 20240315).
            if contract.local_symbol.is_empty() {
                if !contract.trading_class.is_empty()
                    && let Some(expiry) = &contract.last_trade_date_or_contract_month
                {
                    let symbol_str = format!(
                        "{} {} {expiry}",
                        contract.symbol.as_str(),
                        contract.trading_class.as_str(),
                    );
                    NautilusSymbol::from(symbol_str.as_str())
                } else if let Some(expiry) = &contract.last_trade_date_or_contract_month {
                    let symbol_str = format!("{}{expiry}", contract.symbol.as_str());
                    NautilusSymbol::from(symbol_str.as_str())
                } else {
                    NautilusSymbol::from(contract.symbol.as_str())
                }
            } else {
                NautilusSymbol::from(contract.local_symbol.as_str())
            }
        }
        Some(SecurityType::FuturesOption) => {
            if is_hkfe_futures_option_symbol(&contract.local_symbol) {
                return InstrumentId::new(
                    NautilusSymbol::from(contract.local_symbol.as_str()),
                    venue,
                );
            }

            // Any other local symbol without the futures month and strike keeps its security
            // type so the ID maps back to it
            if !contract.local_symbol.is_empty()
                && validate_futures_option_symbol(&contract.local_symbol).is_none()
            {
                let symbol_str = format!(
                    "{}={}",
                    contract.local_symbol,
                    IbSecurityType::FuturesOption
                );
                return InstrumentId::new(NautilusSymbol::from(symbol_str.as_str()), venue);
            }

            if futures_year_digits == FuturesYearDigits::Two {
                match futures_symbol_from_contract(contract, futures_year_digits) {
                    Ok(symbol) => {
                        return InstrumentId::new(NautilusSymbol::from(symbol), venue);
                    }
                    Err(e) => log::warn!(
                        "Falling back to legacy futures option symbol for local symbol '{}': {e}",
                        contract.local_symbol
                    ),
                }
            }

            // FOP: Preserve IB local symbol spacing
            if contract.local_symbol.is_empty() {
                // Fallback construction
                let expiry = expiry_text(&contract.last_trade_date_or_contract_month);
                let right = contract.right.map_or("P", |right| right.as_str());
                let strike_str = format!("{}", contract.strike.unwrap_or_default() as i64);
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
        Some(SecurityType::CFD) => {
            // CFD: If localSymbol matches EUR.USD pattern, convert to EUR/USD, else use symbol with spaces as hyphens
            if !contract.local_symbol.is_empty() && contract.local_symbol.contains('.') {
                let cash_like = contract.local_symbol.as_str().replace('.', "/");
                NautilusSymbol::from(cash_like.as_str())
            } else {
                let symbol_str = contract.symbol.as_str().replace(' ', "-");
                NautilusSymbol::from(symbol_str.as_str())
            }
        }
        // CONTFUT: the root symbol; IB reports the front-month future's localSymbol for it
        Some(SecurityType::ContinuousFuture) => NautilusSymbol::from(contract.symbol.as_str()),
        Some(SecurityType::Commodity) => {
            // CMDTY: Replace spaces with hyphens
            let symbol_str = contract.symbol.as_str().replace(' ', "-");
            NautilusSymbol::from(symbol_str.as_str())
        }
        Some(SecurityType::Bond) => {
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
/// - "AAPL=STK.NASDAQ"
/// - "EUR.USD=CASH.IDEALPRO"
/// - "ESM23=FUT.GLOBEX"
fn contract_to_instrument_id_raw(
    contract: &Contract,
    venue: Option<Venue>,
    futures_year_digits: FuturesYearDigits,
) -> InstrumentId {
    let venue = venue.unwrap_or_else(|| match contract.security_type {
        Some(SecurityType::ForexPair) => Venue::from("IDEALPRO"),
        Some(SecurityType::Crypto) => derive_crypto_venue(contract),
        Some(SecurityType::Future) => Venue::from("GLOBEX"),
        Some(SecurityType::CFD) => Venue::from("IBCFD"),
        Some(SecurityType::Commodity) => Venue::from("IBCMDTY"),
        _ => listing_venue(contract),
    });

    let local_symbol = if futures_year_digits == FuturesYearDigits::Two
        && matches!(
            contract.security_type,
            Some(SecurityType::Future | SecurityType::FuturesOption)
        ) {
        match futures_symbol_from_contract(contract, futures_year_digits) {
            Ok(symbol) => symbol,
            Err(e) => {
                log::warn!(
                    "Falling back to legacy futures symbol for local symbol '{}': {e}",
                    contract.local_symbol
                );
                legacy_raw_local_symbol(contract)
            }
        }
    } else if contract.local_symbol.is_empty()
        || contract.security_type == Some(SecurityType::ContinuousFuture)
    {
        contract.symbol.as_str().to_string()
    } else {
        contract.local_symbol.as_str().to_string()
    };

    let sec_type_str = contract
        .security_type
        .as_ref()
        .and_then(|security_type| IbSecurityType::try_from(security_type).ok())
        .map_or_else(
            || "OTHER".to_string(),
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

/// MIC venues and the IB exchange codes each lists, in order of preference.
///
/// Several MICs list some exchanges, such as CME under XCME, XCEC, XFXS, and GLBX. Converting an
/// exchange to a MIC takes the first MIC that lists it.
const VENUE_MEMBER_EXCHANGES: &[(&str, &[&str])] = &[
    // ICE Endex
    ("NDEX", &["ENDEX"]),
    // CME Group Exchanges
    ("XCME", &["CME"]),
    // COMEX
    ("XCEC", &["COMEX"]),
    ("XFXS", &["CME"]),
    // Chicago Board of Trade Segments
    ("XCBT", &["CBOT"]),
    ("CBCM", &["CBOT"]),
    // New York Mercantile Exchange Segments
    ("XNYM", &["NYMEX"]),
    ("NYUM", &["NYMEX"]),
    // ICE Futures US (formerly NYBOT)
    ("IFUS", &["NYBOT"]),
    // CME Globex, the name Databento uses; an ID on GLBX loads, but contracts take the
    // exchange MICs above
    ("GLBX", &["CBOT", "CME", "NYBOT", "NYMEX"]),
    // US Major Exchanges & Index Venues
    ("XNAS", &["NASDAQ"]),
    ("XNYS", &["NYSE"]),
    ("XASE", &["AMEX"]),
    ("ARCX", &["ARCA"]),
    ("BATS", &["BATS"]),
    ("IEXG", &["IEX"]),
    ("XCBO", &["CBOE"]),
    ("XCBF", &["CFE"]),
    // IB lists US stocks and options on ISE, such as AAPL
    ("XISX", &["ISE"]),
    // Canadian Exchanges
    ("XTSE", &["TSE"]),
    // Montreal Exchange derivatives, such as the 10-year Government of Canada bond future
    ("XMOD", &["CDE"]),
    // ICE Europe Exchanges
    ("IFEU", &["ICEEU", "ICEEUSOFT", "IPE"]),
    // European Exchanges
    ("XLON", &["LSE"]),
    ("XPAR", &["SBF"]),
    ("XETR", &["IBIS"]),
    ("XFRA", &["FWB"]),
    ("XSTU", &["SWB"]),
    ("XEUR", &["DTB", "EUREX", "SOFFEX"]),
    ("XMON", &["MONEP"]),
    ("XMRV", &["MEFFRV"]),
    ("XAMS", &["AEB"]),
    ("XBRU", &["ENEXT.BE"]),
    ("XBRD", &["BELFOX"]),
    ("XLIS", &["BVL"]),
    ("XDUB", &["ISED"]),
    ("XOSL", &["OSE"]),
    ("XSWX", &["EBS", "SIX", "SWX"]),
    ("XSVX", &["VRTX"]),
    ("XMIL", &["BIT", "BVME", "IDEM"]),
    ("XMAD", &["BM"]),
    ("DXEX", &["BATEEN"]),
    ("XWBO", &["VSE"]),
    ("XBUD", &["BUX"]),
    ("XPRA", &["PRA"]),
    ("XWAR", &["WSE"]),
    // Nasdaq Nordic Exchanges
    ("XSTO", &["SFB"]),
    ("XCSE", &["CPH"]),
    ("XHEL", &["HEX"]),
    ("XICE", &["ISB"]),
    // Asia-Pacific Exchanges
    ("XASX", &["ASX"]),
    ("XHKG", &["SEHK"]),
    ("XHKF", &["HKFE"]),
    ("XSES", &["SGX"]),
    ("XOSE", &["OSE.JPN"]),
    ("XTKS", &["TSEJ", "TSE.JPN"]),
    ("XKRX", &["KSE", "KRX"]),
    ("XTAI", &["TWSE"]),
    ("XSHG", &["SEHKNTL", "SSE"]),
    ("XSHE", &["SEHKSZSE"]),
    ("XNSE", &["NSE"]),
    ("XBOM", &["BSE"]),
    // Other Derivatives Exchanges
    ("XSFE", &["SNFE"]),
    ("XEMD", &["MEXDER"]),
    // African, Middle Eastern, South American Exchanges
    ("XMEX", &["MEXI"]),
    ("XJSE", &["JSE"]),
    ("XBOG", &["BVC"]),
    ("XTAE", &["TASE"]),
    ("BVMF", &["BVMF"]),
];

/// Venue to IB exchange mappings.
/// Maps MIC venue codes to lists of IB exchange codes used by Interactive Brokers.
pub static VENUE_MEMBERS: LazyLock<HashMap<&'static str, Vec<&'static str>>> =
    LazyLock::new(|| {
        VENUE_MEMBER_EXCHANGES
            .iter()
            .map(|(venue, exchanges)| (*venue, exchanges.to_vec()))
            .collect()
    });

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
    let venue = venue_exchange(venue);
    let venue = venue.as_str();
    if venue == OPRA_VENUE {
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

pub(crate) fn possible_exchanges_for_instrument(instrument_id: &InstrumentId) -> Vec<String> {
    if is_canonical_occ_option_symbol(instrument_id.symbol.as_str()) {
        return vec![SMART_ROUTER.to_string()];
    }

    possible_exchanges_for_venue(instrument_id.venue.as_str())
}

/// The IB exchange code of SMART routing, which names no market.
pub(crate) const SMART_ROUTER: &str = "SMART";

/// The venue of US options, whose quotes and trades on every US option exchange OPRA disseminates.
const OPRA_VENUE: &str = "OPRA";

// The venue of a contract's exchange, or of the market a contract routed by SMART lives on
fn listing_venue(contract: &Contract) -> Venue {
    let exchange = contract.exchange.as_str();
    if !exchange.is_empty() && exchange != SMART_ROUTER {
        return Venue::from(exchange);
    }

    Venue::from(smart_contract_market(contract, &[]).unwrap_or(SMART_ROUTER))
}

// The market of a contract routed by SMART: OPRA for a US option, including an index option such
// as SPXW, otherwise the primary exchange, else the first other exchange `valid_exchanges` names.
// None when IB names no market
fn smart_contract_market<'a>(
    contract: &'a Contract,
    valid_exchanges: &[&'a str],
) -> Option<&'a str> {
    if contract.security_type == Some(SecurityType::Option) && contract.currency.as_str() == "USD" {
        return Some(OPRA_VENUE);
    }

    let primary_exchange = contract.primary_exchange.as_str();
    if !primary_exchange.is_empty() && primary_exchange != SMART_ROUTER {
        return Some(primary_exchange);
    }

    valid_exchanges
        .iter()
        .copied()
        .find(|exchange| *exchange != SMART_ROUTER)
}

/// Venue lists for different asset classes
const VENUES_CASH: &[&str] = &["IDEALPRO"];
// IB routes crypto to both PAXOS and ZEROHASH (which one applies depends on the
// account/region); accept both.
const VENUES_CRYPTO: &[&str] = &["PAXOS", "ZEROHASH"];
const VENUES_OPT: &[&str] = &["EUREX"];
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
    // Euronext Paris and Amsterdam, MEFF, Nasdaq Stockholm, ICE Endex, and Montreal Exchange
    // derivatives
    "MONEP",
    "FTA",
    "MEFFRV",
    "OMS",
    "ENDEX",
    "CDE",
];
const VENUES_CFD: &[&str] = &["IBCFD"];
const VENUES_CMDTY: &[&str] = &["IBCMDTY"];

// An instrument ID string splits at its last dot, so an IB exchange code with a dot, such as
// OSE.JPN, is the venue OSE/JPN
fn exchange_venue(exchange: &str) -> Venue {
    Venue::from(exchange.replace('.', "/").as_str())
}

fn venue_exchange(venue: &str) -> String {
    venue.replace('/', ".")
}

fn venue_matches(venue_str: &str, venues: &[&str]) -> bool {
    venues.contains(&venue_str)
        || VENUE_MEMBERS
            .get(venue_str)
            .is_some_and(|exchanges| exchanges.iter().any(|exchange| venues.contains(exchange)))
}

fn is_option_venue(venue: &str) -> bool {
    venue_matches(venue, VENUES_OPT)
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

/// Returns the venue `symbol_to_mic_venue` maps the contract's symbol to, by the longest
/// matching prefix.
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
/// 1. Check symbol-specific venue mapping first (prefix matching)
/// 2. Use `VENUE_MEMBERS` mapping if `convert_exchange_to_mic_venue` is enabled
/// 3. Fall back to exchange
pub fn determine_venue_from_contract(
    contract: &Contract,
    symbol_to_mic_venue: &std::collections::HashMap<String, String>,
    convert_exchange_to_mic_venue: bool,
    valid_exchanges: Option<&str>,
) -> String {
    if matches!(contract.security_type, Some(SecurityType::CFD)) {
        return "IBCFD".to_string();
    }

    if matches!(contract.security_type, Some(SecurityType::Commodity)) {
        return "IBCMDTY".to_string();
    }

    if let Some(venue) = symbol_mic_venue(contract, symbol_to_mic_venue) {
        return venue;
    }

    // Use the exchange from the contract (primaryExchange if exchange is SMART)
    let mut exchange = contract.exchange.as_str().to_string();

    if exchange == SMART_ROUTER {
        let valid_exchanges: Vec<&str> = valid_exchanges.map_or_default(|valid_exchanges| {
            valid_exchanges
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .collect()
        });

        if let Some(market) = smart_contract_market(contract, &valid_exchanges) {
            exchange = market.to_string();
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
    VENUE_MEMBER_EXCHANGES
        .iter()
        .find(|(_, exchanges)| exchanges.contains(&exchange))
        .map(|(venue_member, _)| (*venue_member).to_string())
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
    let venue_str = venue_exchange(instrument_id.venue.as_str());

    let derived_exchange = if venue_str == OPRA_VENUE {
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

    if venue_matches(venue_str.as_str(), VENUES_CASH)
        && let Some(captures) = parse_cash_symbol(symbol_str)
    {
        return Contract {
            symbol: Symbol::from(&captures.base),
            security_type: Some(SecurityType::ForexPair),
            exchange: Exchange::from(exchange_str),
            currency: Currency::from(&captures.quote),
            local_symbol: format!("{}.{}", captures.base, captures.quote),
            ..Default::default()
        };
    }

    if venue_matches(venue_str.as_str(), VENUES_CRYPTO)
        && let Some(captures) = parse_crypto_symbol(symbol_str)
    {
        return Contract {
            symbol: Symbol::from(&captures.base),
            security_type: Some(SecurityType::Crypto),
            exchange: Exchange::from(exchange_str),
            currency: Currency::from(&captures.quote),
            local_symbol: format!("{}.{}", captures.base, captures.quote),
            ..Default::default()
        };
    }

    // The OCC date can differ from the last trading date on an AM-settled index option.
    if venue_str == OPRA_VENUE || is_canonical_occ_option_symbol(symbol_str) {
        return Contract {
            security_type: Some(SecurityType::Option),
            exchange: Exchange::from(exchange.unwrap_or(SMART_ROUTER)),
            currency: Currency::from("USD"),
            local_symbol: symbol_str.to_string(),
            ..Default::default()
        };
    }

    // The OCC layout names an option on any venue: SMART, or one of the option's exchanges,
    // such as AMEX or CBOE, which routes its orders to that exchange
    if let Some(opt) = parse_option_symbol(symbol_str) {
        let option_exchange = exchange.unwrap_or_else(|| {
            VENUE_MEMBERS
                .get(venue_str.as_str())
                .and_then(|exchanges| exchanges.first().copied())
                .unwrap_or(venue_str.as_str())
        });

        return Contract {
            symbol: Symbol::from(&opt.symbol),
            security_type: Some(SecurityType::Option),
            exchange: Exchange::from(option_exchange),
            currency: Currency::from(currency.unwrap_or_default()),
            local_symbol: opt.local_symbol,
            last_trade_date_or_contract_month: Some(opt.expiry.into()),
            strike: Some(opt.strike_value),
            right: Some(opt.right),
            ..Default::default()
        };
    }

    if is_option_venue(venue_str.as_str())
        && let Some(opt) = parse_named_option_symbol(symbol_str)
    {
        return Contract {
            symbol: Symbol::from(&opt.trading_class),
            security_type: Some(SecurityType::Option),
            exchange: Exchange::from(exchange_str),
            currency: Currency::from(currency.unwrap_or_default()),
            trading_class: opt.trading_class,
            last_trade_date_or_contract_month: Some(opt.expiry.into()),
            strike: Some(opt.strike_value),
            right: Some(opt.right),
            ..Default::default()
        };
    }

    // Before the futures forms: index symbols such as N225 and ESTX50 read as futures codes
    // The ID names IB's local symbol, and IB finds nothing when the symbol differs from it, as
    // ESTX50 does from SX5E
    if let Some(local_symbol) = symbol_str.strip_prefix('^') {
        return Contract {
            security_type: Some(SecurityType::Index),
            exchange: Exchange::from(exchange_str),
            currency: Currency::from(currency.unwrap_or_default()),
            local_symbol: local_symbol.into(),
            ..Default::default()
        };
    }

    // Handle Futures and Futures Options. A MIC can list stock and futures exchanges, such as
    // XMIL with BIT, BVME, and IDEM, so the requested exchange decides
    if VENUES_FUT.contains(&exchange_str) {
        // Before the futures forms, which would read PHS25000F7 as a June future
        if exchange_str == "HKFE" && is_hkfe_futures_option_symbol(symbol_str) {
            return Contract {
                security_type: Some(SecurityType::FuturesOption),
                exchange: Exchange::from(exchange_str),
                currency: Currency::from(currency.unwrap_or_default()),
                local_symbol: symbol_str.to_string(),
                ..Default::default()
            };
        }

        if let Some(fut) = parse_named_futures_symbol(symbol_str) {
            return Contract {
                symbol: Symbol::from(&fut.underlying),
                security_type: Some(SecurityType::Future),
                exchange: Exchange::from(exchange_str),
                currency: Currency::from(currency.unwrap_or_default()),
                trading_class: fut.trading_class,
                last_trade_date_or_contract_month: Some(fut.expiry.into()),
                ..Default::default()
            };
        }

        // Check for continuous futures (underlying only, no expiry)
        // IB uses FUT with no expiry date to represent continuous futures
        if is_futures_underlying(symbol_str) {
            return Contract {
                symbol: Symbol::from(symbol_str),
                security_type: Some(SecurityType::ContinuousFuture),
                exchange: Exchange::from(exchange_str),
                currency: Currency::from(currency.unwrap_or_default()),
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
                security_type: Some(SecurityType::FuturesOption),
                exchange: Exchange::from(exchange_str),
                currency: Currency::from(currency.unwrap_or_default()),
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

        // Check for regular Futures (FUT). OSE and KSE local symbols name no root or month
        // (161120019, 016Z), so any other symbol on a futures venue is a futures local symbol
        if parse_futures_month_and_year(symbol_str).is_some()
            || symbol_str.chars().any(|c| c.is_ascii_digit())
        {
            return Contract {
                security_type: Some(SecurityType::Future),
                exchange: Exchange::from(exchange_str),
                currency: Currency::from(currency.unwrap_or_default()),
                local_symbol: symbol_str.to_string(),
                ..Default::default()
            };
        }
    }

    if venue_matches(venue_str.as_str(), VENUES_CFD) {
        if let Some(captures) =
            parse_cash_symbol(symbol_str).or_else(|| parse_cfd_cash_symbol(symbol_str))
        {
            return Contract {
                symbol: Symbol::from(&captures.base),
                security_type: Some(SecurityType::CFD),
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
                security_type: Some(SecurityType::CFD),
                exchange: Exchange::from("SMART"),
                currency: Currency::from(""),
                ..Default::default()
            };
        }
    }

    if VENUES_CMDTY.contains(&venue_str.as_str()) {
        let symbol_clean = symbol_str.replace('-', " ");

        return Contract {
            symbol: Symbol::from(&symbol_clean),
            security_type: Some(SecurityType::Commodity),
            exchange: Exchange::from("SMART"),
            currency: Currency::from(""),
            ..Default::default()
        };
    }

    // Default to Stock (STK)
    let symbol_clean = symbol_str.replace('-', " ");

    Contract {
        symbol: Symbol::from(&symbol_clean),
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from("SMART"),
        currency: Currency::from(""), // Will be resolved from contract details
        primary_exchange: Exchange::from(stock_primary_exchange(exchange_str)),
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

    let venue_exchange = venue_exchange(instrument_id.venue.as_str());
    let security_type = IbSecurityType::from_str(sec_type_code)
        .ok()
        .map(IbSecurityType::ibapi_security_type)?;

    let default_exchange =
        if security_type == SecurityType::Option && instrument_id.venue.as_str() == OPRA_VENUE {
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
            security_type: Some(security_type),
            exchange: Exchange::from("SMART"),
            primary_exchange: Exchange::from(stock_primary_exchange(exchange_str)),
            currency: Currency::from(""),
            local_symbol: local_symbol.to_string(),
            ..Default::default()
        },
        SecurityType::CFD | SecurityType::Commodity => Contract {
            security_type: Some(security_type),
            exchange: Exchange::from("SMART"),
            currency: Currency::from(""),
            local_symbol: local_symbol.to_string(),
            ..Default::default()
        },
        SecurityType::Index => Contract {
            security_type: Some(security_type),
            exchange: Exchange::from(exchange_str),
            currency: Currency::from(""),
            local_symbol: local_symbol.to_string(),
            ..Default::default()
        },
        _ => Contract {
            security_type: Some(security_type),
            exchange: Exchange::from(exchange_str),
            currency: Currency::from(""),
            local_symbol: local_symbol.to_string(),
            ..Default::default()
        },
    };

    Some(contract)
}

// IB finds no stock with SMART as its primary exchange (error 200)
fn stock_primary_exchange(exchange: &str) -> &str {
    if exchange == "SMART" { "" } else { exchange }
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
    expiry: ExpirationDate,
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

    // OCC dates are YYMMDD in the 21st century
    let expiry: ExpirationDate = format!("20{}", &remaining[..6]).parse().ok()?;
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
        expiry,
        right: ib_option_right_to_option_right(right),
        local_symbol: symbol.to_string(),
        strike_value,
    })
}

/// Named option symbol captures for formats like "C OESX 20260213 4775".
struct NamedOptionSymbol {
    trading_class: String,
    expiry: ExpirationDate,
    right: OptionRight,
    strike_value: f64,
}

/// Named futures symbol captures for formats like "ESTX50 FESX 20240315".
struct NamedFuturesSymbol {
    underlying: String,
    trading_class: String,
    expiry: ExpirationDate,
}

fn parse_named_futures_symbol(symbol: &str) -> Option<NamedFuturesSymbol> {
    let parts: Vec<&str> = symbol.split_whitespace().collect();
    if parts.len() != 3 {
        return None;
    }

    let expiry: ExpirationDate = parts[2].parse().ok()?;

    Some(NamedFuturesSymbol {
        underlying: parts[0].to_string(),
        trading_class: parts[1].to_string(),
        expiry,
    })
}

fn parse_named_option_symbol(symbol: &str) -> Option<NamedOptionSymbol> {
    let parts: Vec<&str> = symbol.split_whitespace().collect();
    if !(parts.len() == 4 || parts.len() == 5) {
        return None;
    }

    let right = IbOptionRight::from_str(parts[0]).ok()?;

    let expiry: ExpirationDate = parts[2].parse().ok()?;

    Some(NamedOptionSymbol {
        trading_class: parts[1].to_string(),
        expiry,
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

/// Returns the expiry as TWS sends and reads it (`20261218`, `202612`), or an empty string.
pub(crate) fn expiry_text(expiry: &Option<Expiry>) -> String {
    expiry
        .as_ref()
        .map_or_else(String::new, ToString::to_string)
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
    let (year, month) = match &contract.last_trade_date_or_contract_month {
        Some(Expiry::Date(date)) => (i32::from(date.year()), date.month()),
        Some(Expiry::Month(month)) => (i32::from(month.year()), month.month()),
        expiry => anyhow::bail!("Invalid futures contract month '{}'", expiry_text(expiry)),
    };

    let (futures_symbol, suffix) = if contract.security_type == Some(SecurityType::FuturesOption) {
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
    } else if let Some(root) = futures_root_without_local_code(contract) {
        let month = futures_month_code(month)
            .ok_or_else(|| anyhow::anyhow!("Invalid futures contract month {month}"))?;

        let formatted =
            format_futures_symbol(root, month, year, futures_year_digits).ok_or_else(|| {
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

// A future without a local symbol takes its symbol as the root, and one whose local symbol names
// its trading class and last trade date, such as FESX 20261218 M on EUREX, takes the class
fn futures_root_without_local_code(contract: &Contract) -> Option<&str> {
    if contract.local_symbol.is_empty() {
        return Some(contract.symbol.as_str());
    }

    let class = contract.trading_class.as_str();
    let date = contract
        .local_symbol
        .strip_prefix(class)?
        .strip_prefix(' ')?
        .split(' ')
        .next()?;

    (!class.is_empty() && date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()))
        .then_some(class)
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

    let native = format_futures_symbol(parsed.root, parsed.month_code, year, 1)?;
    let local_symbol = suffix.map_or_else(|| native.clone(), |suffix| format!("{native} {suffix}"));

    let mut contract = Contract {
        local_symbol,
        security_type: Some(security_type),
        exchange: Exchange::from(exchange),
        // Without a currency IB matches the contract in any currency; a wrong one finds
        // nothing, such as HSIZ6 on HKFE requested in USD (error 200)
        currency: Currency::from(currency.unwrap_or_default()),
        ..Default::default()
    };

    if contract.security_type == Some(SecurityType::Future) {
        contract.trading_class = parsed.root.to_string();
        contract.last_trade_date_or_contract_month = Some(
            ContractMonth::new(u16::try_from(year).ok()?, month)
                .ok()?
                .into(),
        );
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

/// Whether `symbol` has the layout of an HKFE option local symbol: the trading class, the
/// strike, a letter for the month and right (A to L are calls from January to December, M to X
/// puts), the last digit of the year, and for a weekly option `W` and the week (`W04`).
///
/// Futures options (classes PHS and PHH, such as PHS11600L6) and index options (classes HSI,
/// HHI, and MHI, such as HSI11600L6 and HSI25100L6W04) share it, so the layout alone does not
/// tell the security type; see [`hkfe_index_option_request`].
fn is_hkfe_futures_option_symbol(symbol: &str) -> bool {
    let bytes = symbol.as_bytes();
    let class_len = bytes.iter().take_while(|b| b.is_ascii_uppercase()).count();
    let strike_len = bytes[class_len..]
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .count();
    let month = &bytes[class_len + strike_len..];
    let week = month.get(2..).unwrap_or_default();

    (2..=4).contains(&class_len)
        && strike_len >= 3
        && matches!(month, [b'A'..=b'X', year, ..] if year.is_ascii_digit())
        && (week.is_empty()
            || matches!(week, [b'W', digits @ ..] if !digits.is_empty() && digits.iter().all(u8::is_ascii_digit)))
}

/// Returns the index option request for an HKFE futures option request by local symbol, such as
/// `HSI25600L6` or `HSI25100L6W04`, whose layout is that of a futures option. An HKFE ID of that
/// layout maps to the futures option request, and to this request when IB finds no futures
/// option.
pub(crate) fn hkfe_index_option_request(contract: &Contract) -> Option<Contract> {
    (contract.security_type == Some(SecurityType::FuturesOption)
        && contract.exchange.as_str() == "HKFE"
        && is_hkfe_futures_option_symbol(&contract.local_symbol))
    .then(|| Contract {
        security_type: Some(SecurityType::Option),
        ..contract.clone()
    })
}

// Exchanges listing stocks and futures whose IDs share one form: KSE futures by local symbols
// such as 016Z, and SGX futures such as CNZ26 beside stocks such as BN4 and D05
const VENUES_STK_FUT: &[&str] = &["KSE", "SGX"];

/// Returns the futures request by local symbol for a stock request on an exchange that lists
/// futures under IDs of the stock form, such as `016Z.KSE` or `CNZ26.SGX`. An ID on that exchange
/// maps to the stock request, and to this request when IB finds no stock.
pub(crate) fn futures_local_symbol_request(contract: &Contract) -> Option<Contract> {
    let exchange = contract.primary_exchange.as_str();

    (contract.security_type == Some(SecurityType::Stock) && VENUES_STK_FUT.contains(&exchange))
        .then(|| Contract {
            security_type: Some(SecurityType::Future),
            exchange: contract.primary_exchange.clone(),
            currency: contract.currency.clone(),
            local_symbol: contract.symbol.to_string(),
            ..Default::default()
        })
}

/// Returns the continuous-future request by the instrument ID's symbol for a futures or stock
/// request on an exchange that lists futures, such as `ESTX50.EUREX`, `N225.OSE/JPN`, or
/// `K200.KSE`. IB continuous-future symbols can be longer than three letters or hold digits, so
/// such an ID maps to a futures or stock request, and to this request when IB finds neither.
pub(crate) fn continuous_future_request(
    instrument_id: &InstrumentId,
    contract: &Contract,
) -> Option<Contract> {
    let exchange = match contract.security_type {
        Some(SecurityType::Future) => &contract.exchange,
        Some(SecurityType::Stock) => &contract.primary_exchange,
        _ => return None,
    };
    let symbol = instrument_id.symbol.as_str();

    ((VENUES_FUT.contains(&exchange.as_str()) || VENUES_STK_FUT.contains(&exchange.as_str()))
        && symbol.bytes().all(|b| b.is_ascii_alphanumeric()))
    .then(|| Contract {
        symbol: Symbol::from(symbol),
        security_type: Some(SecurityType::ContinuousFuture),
        exchange: exchange.clone(),
        currency: contract.currency.clone(),
        ..Default::default()
    })
}

// Exchanges naming options by local symbols that read as stock or futures symbols, such as
// K200220L6.KS on KSE, 131127718 on OSE.JPN, and TCH DEC26 640 P on SEHK
const VENUES_LOCAL_SYMBOL_OPT: &[&str] = &["KSE", "OSE.JPN", "SEHK"];

/// Returns the option request by local symbol for a stock request, or a futures request by a
/// local symbol in no futures form, on an exchange that names options by such local symbols,
/// such as `K200220L6.KS.KSE`, `131127718.OSE/JPN`, or `TCH DEC26 640 P.SEHK`. Such an ID maps to
/// the stock or futures request, and to this request when IB finds neither.
pub(crate) fn option_local_symbol_request(contract: &Contract) -> Option<Contract> {
    let (exchange, local_symbol) = match contract.security_type {
        Some(SecurityType::Stock) => (&contract.primary_exchange, contract.symbol.as_str()),
        Some(SecurityType::Future) if contract.trading_class.is_empty() => {
            (&contract.exchange, contract.local_symbol.as_str())
        }
        _ => return None,
    };

    (VENUES_LOCAL_SYMBOL_OPT.contains(&exchange.as_str()) && !local_symbol.is_empty()).then(|| {
        Contract {
            security_type: Some(SecurityType::Option),
            exchange: exchange.clone(),
            currency: contract.currency.clone(),
            local_symbol: local_symbol.to_string(),
            ..Default::default()
        }
    })
}

/// Returns the request by local symbol for a stock request whose symbol is IB's local symbol of
/// the stock, such as `NOA3` for Nokia, whose symbol is `NOKIA`. IB finds the stock by its local
/// symbol on SMART only without a primary exchange: Nokia's local symbol `NOA3` with its primary
/// exchange HEX draws error 200.
pub(crate) fn stock_local_symbol_request(contract: &Contract) -> Option<Contract> {
    (contract.security_type == Some(SecurityType::Stock)
        && !contract.symbol.as_str().is_empty()
        && !contract.primary_exchange.as_str().is_empty())
    .then(|| Contract {
        security_type: Some(SecurityType::Stock),
        exchange: Exchange::from(SMART_ROUTER),
        currency: contract.currency.clone(),
        local_symbol: contract.symbol.as_str().to_string(),
        ..Default::default()
    })
}

/// Returns the request by trading class and contract month for a futures request by a root and
/// month local symbol, such as `FESXZ6` for `FESXZ26.EUREX`. EUREX local symbols name the last
/// trade date instead, such as `FESX 20261218 M`, and IB finds the contract when the symbol
/// repeats the trading class.
pub(crate) fn futures_class_month_request(contract: &Contract) -> Option<Contract> {
    (contract.security_type == Some(SecurityType::Future)
        && !contract.local_symbol.is_empty()
        && !contract.trading_class.is_empty()
        && contract.last_trade_date_or_contract_month.is_some())
    .then(|| Contract {
        symbol: Symbol::from(contract.trading_class.as_str()),
        local_symbol: String::new(),
        ..contract.clone()
    })
}

/// Returns the requests by local symbol and contract month without a trading class for a
/// futures request by a local symbol and the trading class read from it: the local symbol with a
/// one-digit year, then with a two-digit year. The contract month keeps IB from answering the
/// local symbol's contract of another decade, such as `ESZ6` for `ESZ36.CME`. The mini IBEX future's trading class is `MIX`, not the root `M3FMIX` of its local
/// symbol, and IB finds `M3FMIXZ26.MEFFRV` by `M3FMIXZ6` on MEFFRV without a trading class. IB
/// gives futures on CDE local symbols with a two-digit year, such as `CGBZ26`, and finds none by
/// `CGBZ6` or by its trading class and contract month.
pub(crate) fn futures_classless_requests(contract: &Contract) -> Vec<Contract> {
    if contract.security_type != Some(SecurityType::Future)
        || contract.local_symbol.is_empty()
        || contract.trading_class.is_empty()
    {
        return Vec::new();
    }

    let two_digit = parse_futures_code(&contract.local_symbol).and_then(|parsed| {
        let year = match contract.last_trade_date_or_contract_month.as_ref()? {
            Expiry::Date(date) => i32::from(date.year()),
            Expiry::Month(month) => i32::from(month.year()),
            Expiry::Unknown(_) => return None,
        };
        format_futures_symbol(parsed.root, parsed.month_code, year, 2)
    });

    std::iter::once(contract.local_symbol.clone())
        .chain(two_digit)
        .map(|local_symbol| Contract {
            security_type: Some(SecurityType::Future),
            exchange: contract.exchange.clone(),
            currency: contract.currency.clone(),
            local_symbol,
            last_trade_date_or_contract_month: contract.last_trade_date_or_contract_month.clone(),
            ..Default::default()
        })
        .collect()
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
    use ibapi::contracts::{
        Contract, Currency, Exchange, Expiry, OptionRight, SecurityType, Symbol,
    };
    use nautilus_model::identifiers::{
        InstrumentId, Symbol as NautilusSymbol, Venue, futures::FuturesYearDigits,
    };
    use rstest::rstest;

    use super::{
        Symbology, continuous_future_request, exchange_to_mic_venue, expiry_text,
        futures_class_month_request, futures_classless_requests, futures_local_symbol_request,
        hkfe_index_option_request, instrument_id_to_contract, option_local_symbol_request,
        possible_exchanges_for_instrument, possible_exchanges_for_venue, symbol_mic_venue,
    };
    use crate::config::SymbologyMethod;

    // EUREX local symbols name the trading class and the last trade date, such as FESX 20261218 M
    // for the ESTX50 future, and IB finds the contract by trading class and month, not by
    // a root and month local symbol
    #[rstest]
    #[case::fesx(
        "ESTX50",
        "FESX 20261218 M",
        "FESX",
        "20261218",
        "FESXZ26.EUREX",
        "FESXZ6"
    )]
    #[case::fgbl(
        "GBL",
        "FGBL 20261208 M",
        "FGBL",
        "20261208",
        "FGBLZ26.EUREX",
        "FGBLZ6"
    )]
    fn test_eurex_futures_round_trip(
        #[case] symbol: &str,
        #[case] local_symbol: &str,
        #[case] trading_class: &str,
        #[case] last_trade_date: &str,
        #[case] expected_id: InstrumentId,
        #[case] requested_local_symbol: &str,
    ) {
        let symbology = Symbology::new(SymbologyMethod::Simplified);
        let contract = Contract {
            symbol: Symbol::from(symbol),
            security_type: Some(SecurityType::Future),
            exchange: Exchange::from("EUREX"),
            local_symbol: local_symbol.to_string(),
            trading_class: trading_class.to_string(),
            last_trade_date_or_contract_month: last_trade_date.parse().ok(),
            ..Default::default()
        };

        let instrument_id = symbology.instrument_id(&contract, None).unwrap();
        let request = symbology.contract(expected_id, None).unwrap();
        let fallback = futures_class_month_request(&request);

        assert_eq!(instrument_id, expected_id);
        assert_eq!(request.local_symbol, requested_local_symbol);
        assert_eq!(
            fallback,
            Some(Contract {
                symbol: Symbol::from(trading_class),
                security_type: Some(SecurityType::Future),
                exchange: Exchange::from("EUREX"),
                currency: Currency::from(""),
                trading_class: trading_class.to_string(),
                last_trade_date_or_contract_month: "202612".parse().ok(),
                ..Default::default()
            })
        );
    }

    // OSE futures have local symbols that name no root or month, such as the N225 161120018 and
    // N225 mini 161120019 on paper TWS, and OSE's exchange code has a dot, which an instrument ID
    // string splits at
    #[rstest]
    #[case::ose_n225("N225", "OSE.JPN", "161120018", "225", "161120018.OSE/JPN")]
    #[case::ose_n225_mini("N225M", "OSE.JPN", "161120019", "225M", "161120019.OSE/JPN")]
    fn test_futures_with_opaque_local_symbol_round_trip(
        #[case] symbol: &str,
        #[case] exchange: &str,
        #[case] local_symbol: &str,
        #[case] trading_class: &str,
        #[case] expected_id: &str,
    ) {
        let symbology = Symbology::new(SymbologyMethod::Simplified);
        let contract = Contract {
            symbol: Symbol::from(symbol),
            security_type: Some(SecurityType::Future),
            exchange: Exchange::from(exchange),
            local_symbol: local_symbol.to_string(),
            trading_class: trading_class.to_string(),
            last_trade_date_or_contract_month: "20261210".parse().ok(),
            ..Default::default()
        };

        let instrument_id = symbology.instrument_id(&contract, None).unwrap();
        let parsed = InstrumentId::from(instrument_id.to_string().as_str());
        let request = symbology.contract(parsed, None).unwrap();

        assert_eq!(instrument_id.to_string(), expected_id);
        assert_eq!(parsed, instrument_id);
        assert_eq!(request.security_type, Some(SecurityType::Future));
        assert_eq!(request.exchange.as_str(), exchange);
        assert_eq!(request.local_symbol, local_symbol);
        assert_eq!(
            possible_exchanges_for_venue(parsed.venue.as_str()),
            vec![exchange]
        );
    }

    #[rstest]
    fn test_ib_contract_to_instrument_id_simplified_normalizes_occ_option_root() {
        let contract = Contract {
            symbol: Symbol::from("SPXW"),
            security_type: Some(SecurityType::Option),
            exchange: Exchange::from("SMART"),
            currency: Currency::from("USD"),
            local_symbol: "SPXW260313P06630000".to_string(),
            last_trade_date_or_contract_month: "260313".parse().ok(),
            right: Some(OptionRight::Put),
            strike: Some(6630.0),
            ..Default::default()
        };

        let instrument_id = Symbology::new(SymbologyMethod::Simplified)
            .instrument_id(&contract, None)
            .unwrap();

        assert_eq!(
            instrument_id,
            InstrumentId::from("SPXW  260313P06630000.OPRA")
        );
    }

    #[rstest]
    fn test_ib_contract_to_instrument_id_simplified_formats_named_option_without_local_symbol() {
        let contract = Contract {
            symbol: Symbol::from("OESX"),
            security_type: Some(SecurityType::Option),
            exchange: Exchange::from("EUREX"),
            currency: Currency::from("EUR"),
            trading_class: "OESX".to_string(),
            local_symbol: String::new(),
            last_trade_date_or_contract_month: "20260213".parse().ok(),
            right: Some(OptionRight::Call),
            strike: Some(4775.0),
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
            security_type: Some(SecurityType::FuturesOption),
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
    #[case(SymbologyMethod::Simplified, "ES.XCME")]
    #[case(SymbologyMethod::Raw, "ES=CONTFUT.XCME")]
    fn test_ib_contract_to_instrument_id_names_continuous_future_by_root(
        #[case] method: SymbologyMethod,
        #[case] expected: &str,
    ) {
        // Contract details for ES CONTFUT, which carry the front-month future's local symbol
        let contract = Contract {
            contract_id: 515_416_632,
            symbol: Symbol::from("ES"),
            security_type: Some(SecurityType::ContinuousFuture),
            exchange: Exchange::from("CME"),
            currency: Currency::from("USD"),
            local_symbol: "ESZ6".to_string(),
            last_trade_date_or_contract_month: "20261218".parse().ok(),
            ..Default::default()
        };

        let instrument_id = Symbology::new(method)
            .instrument_id(&contract, Some(Venue::from("XCME")))
            .unwrap();

        assert_eq!(instrument_id, InstrumentId::from(expected));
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
            security_type: Some(security_type),
            exchange: Exchange::from("CME"),
            currency: Currency::from("USD"),
            local_symbol: local_symbol.to_string(),
            last_trade_date_or_contract_month: "202612".parse().ok(),
            ..Default::default()
        };

        let instrument_id = Symbology::new(SymbologyMethod::Simplified)
            .with_futures_year_digits(FuturesYearDigits::One)
            .instrument_id(&contract, Some(Venue::from("XCME")))
            .unwrap();

        assert_eq!(instrument_id, InstrumentId::from(expected));
    }

    // Local symbols, months, and rights as paper TWS listed them for HSI (PHS) and HHI (PHH)
    // futures options on 2026-11-24
    #[rstest]
    #[case("PHS11600L6", "HSI", "20261218", 11_600.0, OptionRight::Call)]
    #[case("PHS23000X6", "HSI", "20261218", 23_000.0, OptionRight::Put)]
    #[case("PHS25000F7", "HSI", "20270618", 25_000.0, OptionRight::Call)]
    #[case("PHS25000R7", "HSI", "20270618", 25_000.0, OptionRight::Put)]
    #[case("PHH9900A7", "HHI.HK", "20270115", 9_900.0, OptionRight::Call)]
    #[case("PHH10000U7", "HHI.HK", "20270917", 10_000.0, OptionRight::Put)]
    fn test_hkfe_futures_option_round_trips_local_symbol(
        #[values(FuturesYearDigits::One, FuturesYearDigits::Two)] digits: FuturesYearDigits,
        #[case] local_symbol: &str,
        #[case] symbol: &str,
        #[case] expiry: &str,
        #[case] strike: f64,
        #[case] right: OptionRight,
    ) {
        let symbology =
            Symbology::new(SymbologyMethod::Simplified).with_futures_year_digits(digits);
        let contract = Contract {
            symbol: Symbol::from(symbol),
            security_type: Some(SecurityType::FuturesOption),
            exchange: Exchange::from("HKFE"),
            currency: Currency::from("HKD"),
            local_symbol: local_symbol.to_string(),
            trading_class: local_symbol[..3].to_string(),
            last_trade_date_or_contract_month: expiry.parse().ok(),
            strike: Some(strike),
            right: Some(right),
            ..Default::default()
        };

        let instrument_id = symbology
            .instrument_id(&contract, Some(Venue::from("HKFE")))
            .unwrap();
        let request = symbology.contract(instrument_id, Some("HKFE")).unwrap();

        assert_eq!(
            instrument_id,
            InstrumentId::from(format!("{local_symbol}.HKFE").as_str())
        );
        assert_eq!(request.security_type, Some(SecurityType::FuturesOption));
        assert_eq!(request.local_symbol, local_symbol);
        assert_eq!(request.exchange.as_str(), "HKFE");
        assert_eq!(request.currency.as_str(), "");
        assert_eq!(request.symbol.as_str(), "");
        assert_eq!(request.strike, None);
        assert_eq!(request.right, None);
    }

    // HKFE futures and other symbols keep their forms; another symbol on a futures venue is a
    // futures local symbol
    #[rstest]
    #[case("HSIZ6", "HKFE", SecurityType::Future)]
    #[case("HHIF7", "HKFE", SecurityType::Future)]
    #[case("HSI25100L6W04", "HKFE", SecurityType::FuturesOption)]
    #[case("HSI25100L6W", "HKFE", SecurityType::Future)]
    #[case("PHS11600Z6", "HKFE", SecurityType::Future)]
    #[case("PHS11600L6", "NYSE", SecurityType::Stock)]
    fn test_hkfe_futures_option_form_needs_its_layout_and_exchange(
        #[case] symbol: &str,
        #[case] venue: &str,
        #[case] expected: SecurityType,
    ) {
        let instrument_id = InstrumentId::new(NautilusSymbol::from(symbol), Venue::from(venue));

        let request = Symbology::new(SymbologyMethod::Simplified)
            .with_futures_year_digits(FuturesYearDigits::One)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(request.security_type, Some(expected));
    }

    // A futures option local symbol in no known form keeps the raw form
    #[rstest]
    fn test_futures_option_local_symbol_in_no_form_keeps_raw_form(
        #[values(FuturesYearDigits::One, FuturesYearDigits::Two)] digits: FuturesYearDigits,
    ) {
        let symbology =
            Symbology::new(SymbologyMethod::Simplified).with_futures_year_digits(digits);
        let contract = Contract {
            symbol: Symbol::from("HSI"),
            security_type: Some(SecurityType::FuturesOption),
            exchange: Exchange::from("HKFE"),
            currency: Currency::from("HKD"),
            local_symbol: "PHS11600L".to_string(),
            trading_class: "PHS".to_string(),
            last_trade_date_or_contract_month: "20261204".parse().ok(),
            strike: Some(11_600.0),
            right: Some(OptionRight::Call),
            ..Default::default()
        };

        let instrument_id = symbology
            .instrument_id(&contract, Some(Venue::from("HKFE")))
            .unwrap();
        let request = symbology.contract(instrument_id, Some("HKFE")).unwrap();

        assert_eq!(instrument_id, InstrumentId::from("PHS11600L=FOP.HKFE"));
        assert_eq!(request.security_type, Some(SecurityType::FuturesOption));
        assert_eq!(request.local_symbol, "PHS11600L");
        assert_eq!(request.exchange.as_str(), "HKFE");
        assert_eq!(request.currency.as_str(), "");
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
            security_type: Some(security_type),
            exchange: Exchange::from("NYMEX"),
            currency: Currency::from("USD"),
            local_symbol: local_symbol.to_string(),
            last_trade_date_or_contract_month: last_trade_date.parse().ok(),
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
            security_type: Some(SecurityType::Future),
            exchange: Exchange::from("CBOT"),
            currency: Currency::from("USD"),
            local_symbol: "ZC   DEC 26".to_string(),
            last_trade_date_or_contract_month: "20261214".parse().ok(),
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
            security_type: Some(SecurityType::FuturesOption),
            exchange: Exchange::from("CME"),
            currency: Currency::from("USD"),
            local_symbol: String::new(),
            last_trade_date_or_contract_month: "20261218".parse().ok(),
            right: Some(OptionRight::Put),
            strike: Some(5000.0),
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

        assert_eq!(contract.security_type, Some(security_type));
        assert_eq!(contract.local_symbol.as_str(), symbol);
        assert_eq!(contract.exchange.as_str(), "CME");
        assert_eq!(contract.currency.as_str(), "");
        assert!(contract.symbol.as_str().is_empty());
        assert!(contract.trading_class.is_empty());
        assert!(contract.last_trade_date_or_contract_month.is_none());
        assert_eq!(contract.right, None);
        assert_eq!(contract.strike, None);
    }

    #[rstest]
    fn test_instrument_id_to_ib_contract_parses_named_option_symbol() {
        let instrument_id = InstrumentId::from("C OESX 20260213 4775.EUREX");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, Some(SecurityType::Option));
        assert_eq!(contract.exchange.as_str(), "EUREX");
        assert_eq!(contract.symbol.as_str(), "OESX");
        assert_eq!(contract.trading_class.as_str(), "OESX");
        assert_eq!(
            expiry_text(&contract.last_trade_date_or_contract_month),
            "20260213"
        );
        assert_eq!(contract.right.map(|right| right.as_str()), Some("C"));
        assert_eq!(contract.strike, Some(4775.0));
    }

    #[rstest]
    #[case::amex("AMEX", "AMEX")]
    #[case::cboe("CBOE", "CBOE")]
    #[case::phlx("PHLX", "PHLX")]
    #[case::ise("ISE", "ISE")]
    #[case::box_exchange("BOX", "BOX")]
    #[case::pse("PSE", "PSE")]
    #[case::bats("BATS", "BATS")]
    #[case::nasdaqom("NASDAQOM", "NASDAQOM")]
    #[case::cboe_mic("XCBO", "CBOE")]
    fn test_instrument_id_to_ib_contract_uses_explicit_occ_exchange(
        #[case] venue: &str,
        #[case] exchange: &str,
    ) {
        let symbology = Symbology::new(SymbologyMethod::Simplified);
        let instrument_id = InstrumentId::from(format!("AAPL  261218C00350000.{venue}").as_str());

        let contract = symbology.contract(instrument_id, None).unwrap();
        let requested = symbology.contract(instrument_id, Some(exchange)).unwrap();

        assert_eq!(contract.security_type, Some(SecurityType::Option));
        assert_eq!(contract.exchange.as_str(), "SMART");
        assert_eq!(contract.local_symbol, "AAPL  261218C00350000");
        assert_eq!(requested.local_symbol, contract.local_symbol);
        assert_eq!(requested.security_type, Some(SecurityType::Option));
        assert_eq!(requested.exchange.as_str(), exchange);
    }

    #[rstest]
    fn test_direct_option_contract_round_trips_on_its_exchange() {
        let symbology = Symbology::new(SymbologyMethod::Simplified);
        let contract = Contract {
            symbol: Symbol::from("AAPL"),
            security_type: Some(SecurityType::Option),
            exchange: Exchange::from("CBOE"),
            currency: Currency::from("USD"),
            local_symbol: "AAPL  261218C00350000".to_string(),
            ..Default::default()
        };

        let instrument_id = symbology
            .instrument_id(&contract, Some(Venue::from("CBOE")))
            .unwrap();
        let request = symbology.contract(instrument_id, Some("CBOE")).unwrap();

        assert_eq!(
            instrument_id,
            InstrumentId::from("AAPL  261218C00350000.CBOE")
        );
        assert_eq!(request.security_type, Some(SecurityType::Option));
        assert_eq!(request.exchange.as_str(), "CBOE");
        assert_eq!(request.local_symbol.as_str(), "AAPL  261218C00350000");
    }

    #[rstest]
    #[case::futures_option(SecurityType::FuturesOption, "HKFE", "PHS25600L6", true)]
    #[case::index_option(SecurityType::FuturesOption, "HKFE", "HSI25600X6", true)]
    #[case::weekly_index_option(SecurityType::FuturesOption, "HKFE", "HSI25100L6W04", true)]
    #[case::week_without_number(SecurityType::FuturesOption, "HKFE", "HSI25100L6W", false)]
    #[case::future(SecurityType::Future, "HKFE", "HSIZ6", false)]
    #[case::other_exchange(SecurityType::FuturesOption, "CME", "PHS25600L6", false)]
    #[case::option_request(SecurityType::Option, "HKFE", "HSI25600L6", false)]
    fn test_hkfe_index_option_request(
        #[case] security_type: SecurityType,
        #[case] exchange: &str,
        #[case] local_symbol: &str,
        #[case] expected: bool,
    ) {
        let contract = Contract {
            security_type: Some(security_type),
            exchange: Exchange::from(exchange),
            currency: Currency::from("HKD"),
            local_symbol: local_symbol.to_string(),
            ..Default::default()
        };

        let request = hkfe_index_option_request(&contract);

        let expected = expected.then(|| Contract {
            security_type: Some(SecurityType::Option),
            ..contract.clone()
        });
        assert_eq!(request, expected);
    }

    // KSE, OSE.JPN, and SEHK name options by local symbols that read as stock or futures symbols;
    // on paper TWS an option request by each local symbol finds the option
    #[rstest]
    #[case::kse("K200220L6.KS.KSE", Some(("KSE", "K200220L6.KS")))]
    #[case::ose("131127718.OSE/JPN", Some(("OSE.JPN", "131127718")))]
    #[case::sehk("TCH DEC26 640 P.SEHK", Some(("SEHK", "TCH DEC26 640 P")))]
    #[case::other_stock("AAPL.NASDAQ", None)]
    #[case::futures_code("ESZ26.CME", None)]
    #[case::ose_futures_code("NKZ26.OSE/JPN", None)]
    fn test_option_local_symbol_request(
        #[case] instrument_id: InstrumentId,
        #[case] expected: Option<(&str, &str)>,
    ) {
        let symbology = Symbology::new(SymbologyMethod::Simplified);
        let contract = symbology
            .contract(
                instrument_id,
                Some(instrument_id.venue.as_str().replace('/', ".").as_str()),
            )
            .unwrap();

        let request = option_local_symbol_request(&contract);

        let expected = expected.map(|(exchange, local_symbol)| Contract {
            security_type: Some(SecurityType::Option),
            exchange: Exchange::from(exchange),
            currency: Currency::from(""),
            local_symbol: local_symbol.to_string(),
            ..Default::default()
        });
        assert_eq!(request, expected);
    }

    // Futures on these exchanges, as paper TWS lists them, are requested as futures, on the
    // exchange or its MIC, not as stocks: the CAC 40 future FCEZ6 on MONEP, the IBEX future
    // M3FMIXZ6 on MEFFRV, the OMXS30 future OMXS306L on OMS, the AEX future FTIZ6 on FTA, the
    // TTF gas future TFMF7 on ENDEX, and the Canadian 10-year bond future CGBZ26 on CDE
    #[rstest]
    #[case::monep("FCEZ26.MONEP", "MONEP")]
    #[case::monep_mic("FCEZ26.XMON", "MONEP")]
    #[case::meffrv("M3FMIXZ26.MEFFRV", "MEFFRV")]
    #[case::meffrv_mic("M3FMIXZ26.XMRV", "MEFFRV")]
    #[case::oms("OMXS306L.OMS", "OMS")]
    #[case::fta("FTIZ26.FTA", "FTA")]
    #[case::endex("TFMF27.ENDEX", "ENDEX")]
    #[case::endex_mic("TFMF27.NDEX", "ENDEX")]
    #[case::cde("CGBZ26.CDE", "CDE")]
    #[case::cde_mic("CGBZ26.XMOD", "CDE")]
    fn test_futures_exchange_ids_request_futures(
        #[case] instrument_id: InstrumentId,
        #[case] exchange: &str,
    ) {
        let symbology = Symbology::new(SymbologyMethod::Simplified);

        let contract = symbology.contract(instrument_id, None).unwrap();

        assert_eq!(
            (contract.security_type, contract.exchange.as_str()),
            (Some(SecurityType::Future), exchange)
        );
    }

    // CFDs take the IBCFD pseudo-venue, so SMART selects no CFD: on paper TWS a CFD request for
    // AAPL on SMART finds the AAPL CFD (AAPLn)
    #[rstest]
    #[case::stock_on_listing("AAPL.NASDAQ", SecurityType::Stock, "NASDAQ")]
    #[case::index_cfd("IBDE30.IBCFD", SecurityType::CFD, "")]
    #[case::cash_cfd("EUR/USD.IBCFD", SecurityType::CFD, "")]
    fn test_smart_id_is_not_a_cfd(
        #[case] instrument_id: InstrumentId,
        #[case] security_type: SecurityType,
        #[case] primary_exchange: &str,
    ) {
        let contract = instrument_id_to_contract(
            instrument_id,
            Some(instrument_id.venue.as_str()),
            FuturesYearDigits::Two,
            2026,
            None,
        );

        assert_eq!(contract.security_type, Some(security_type));
        assert_eq!(contract.exchange.as_str(), "SMART");
        assert_eq!(contract.primary_exchange.as_str(), primary_exchange);
    }

    // XMIL lists the stock exchanges BIT and BVME and the futures exchange IDEM, so the exchange
    // a request goes to decides between a stock and a future: ENI loads as a stock on BVME
    // and as the ENI stock future on IDEM
    #[rstest]
    #[case::derived("ENI.XMIL", None, SecurityType::Stock, "BIT")]
    #[case::stock_exchange("ENI.XMIL", Some("BVME"), SecurityType::Stock, "BVME")]
    #[case::digit_symbol("A2A.XMIL", Some("BVME"), SecurityType::Stock, "BVME")]
    #[case::futures_exchange("ENI.XMIL", Some("IDEM"), SecurityType::ContinuousFuture, "IDEM")]
    #[case::futures_mic("ESZ26.XCME", None, SecurityType::Future, "CME")]
    fn test_mixed_mic_request_follows_the_exchange(
        #[case] instrument_id: InstrumentId,
        #[case] exchange: Option<&str>,
        #[case] security_type: SecurityType,
        #[case] expected_exchange: &str,
    ) {
        let contract =
            instrument_id_to_contract(instrument_id, exchange, FuturesYearDigits::Two, 2026, None);

        let request_exchange = if security_type == SecurityType::Stock {
            contract.primary_exchange.as_str()
        } else {
            contract.exchange.as_str()
        };
        assert_eq!(contract.security_type, Some(security_type));
        assert_eq!(request_exchange, expected_exchange);
    }

    // IB index symbols can hold digits or read as a futures code, such as N225 and ESTX50 (root
    // EST, November 2050), so the index prefix decides before the futures forms. An index ID
    // names IB's local symbol, which can differ from its symbol: on paper TWS a request for SX5E
    // on EUREX finds the Euro STOXX 50 (symbol ESTX50) by local symbol alone and nothing with
    // SX5E as its symbol too
    #[rstest]
    #[case::ose("^N225.OSE/JPN", "OSE.JPN", "N225")]
    #[case::cboe_digits("^VIX9D.CBOE", "CBOE", "VIX9D")]
    #[case::cboe_month_code("^VIX3M.CBOE", "CBOE", "VIX3M")]
    #[case::eurex_local_symbol("^SX5E.EUREX", "EUREX", "SX5E")]
    #[case::eurex_futures_code("^ESTX50.EUREX", "EUREX", "ESTX50")]
    #[case::ose_mic("^N225.XOSE", "OSE.JPN", "N225")]
    fn test_index_on_futures_venue_maps_to_index(
        #[case] instrument_id: InstrumentId,
        #[case] exchange: &str,
        #[case] local_symbol: &str,
    ) {
        let contract =
            instrument_id_to_contract(instrument_id, None, FuturesYearDigits::Two, 2026, None);

        assert_eq!(contract.security_type, Some(SecurityType::Index));
        assert_eq!(contract.exchange.as_str(), exchange);
        assert_eq!(contract.local_symbol, local_symbol);
        assert_eq!(contract.symbol.as_str(), "");
    }

    // IB continuous-future symbols can be longer than three letters or hold digits, such as
    // ESTX50 on EUREX, N225 on OSE.JPN, and K200 on KSE, which read as a future or a stock
    #[rstest]
    #[case::eurex("ESTX50.EUREX", Some(("EUREX", "ESTX50")))]
    #[case::ose("N225.OSE/JPN", Some(("OSE.JPN", "N225")))]
    #[case::kse("K200.KSE", Some(("KSE", "K200")))]
    #[case::stock("AAPL.NASDAQ", None)]
    #[case::index("^DAX.EUREX", None)]
    #[case::continuous_future("ES.CME", None)]
    #[case::futures_option("ESZ26 P5000.CME", None)]
    fn test_continuous_future_request(
        #[case] instrument_id: InstrumentId,
        #[case] expected: Option<(&str, &str)>,
    ) {
        let symbology = Symbology::new(SymbologyMethod::Simplified);
        let contract = symbology
            .contract(
                instrument_id,
                Some(instrument_id.venue.as_str().replace('/', ".").as_str()),
            )
            .unwrap();

        let request = continuous_future_request(&instrument_id, &contract);

        let expected = expected.map(|(exchange, symbol)| Contract {
            symbol: Symbol::from(symbol),
            security_type: Some(SecurityType::ContinuousFuture),
            exchange: Exchange::from(exchange),
            currency: Currency::from(""),
            ..Default::default()
        });
        assert_eq!(request, expected);
    }

    // KSE and SGX list futures by local symbols that read as stock symbols, and SGX stock
    // symbols such as BN4 read as futures symbols, so a stock request falls back to a futures one
    #[rstest]
    #[case::kse_future("016Z.KSE", Some(("KSE", "016Z")))]
    #[case::sgx_future("CNZ26.SGX", Some(("SGX", "CNZ26")))]
    #[case::sgx_stock("BN4.SGX", Some(("SGX", "BN4")))]
    #[case::other_venue("AAPL.NASDAQ", None)]
    #[case::futures_venue("ESZ26.CME", None)]
    fn test_futures_local_symbol_request(
        #[case] instrument_id: InstrumentId,
        #[case] expected: Option<(&str, &str)>,
    ) {
        let symbology = Symbology::new(SymbologyMethod::Simplified);
        let contract = symbology
            .contract(instrument_id, Some(instrument_id.venue.as_str()))
            .unwrap();

        let request = futures_local_symbol_request(&contract);

        let expected = expected.map(|(exchange, local_symbol)| Contract {
            security_type: Some(SecurityType::Future),
            exchange: Exchange::from(exchange),
            currency: Currency::from(""),
            local_symbol: local_symbol.to_string(),
            ..Default::default()
        });
        assert_eq!(request, expected);
    }

    // The one- and two-digit years take the decade of the contract month, also across a decade
    // boundary, and a contract month of no known form leaves the two-digit request out
    #[rstest]
    #[case::cde("CGBZ6", "202612", &["CGBZ6", "CGBZ26"])]
    #[case::decade_end("ESZ9", "202912", &["ESZ9", "ESZ29"])]
    #[case::decade_start("ESH0", "203003", &["ESH0", "ESH30"])]
    #[case::last_trade_date("ESZ6", "20261218", &["ESZ6", "ESZ26"])]
    #[case::unknown_month("ESZ6", "20430504 16:00 Europe/London", &["ESZ6"])]
    fn test_futures_classless_requests(
        #[case] local_symbol: &str,
        #[case] month: &str,
        #[case] expected: &[&str],
    ) {
        let month: Expiry = month
            .parse()
            .unwrap_or_else(|_| Expiry::Unknown(month.to_string()));
        let contract = Contract {
            symbol: Symbol::from("ES"),
            security_type: Some(SecurityType::Future),
            exchange: Exchange::from("CDE"),
            currency: Currency::from("CAD"),
            local_symbol: local_symbol.to_string(),
            trading_class: "ES".to_string(),
            last_trade_date_or_contract_month: Some(month.clone()),
            ..Default::default()
        };

        let requests = futures_classless_requests(&contract);

        let expected: Vec<Contract> = expected
            .iter()
            .map(|local_symbol| Contract {
                security_type: Some(SecurityType::Future),
                exchange: Exchange::from("CDE"),
                currency: Currency::from("CAD"),
                local_symbol: (*local_symbol).to_string(),
                last_trade_date_or_contract_month: Some(month.clone()),
                ..Default::default()
            })
            .collect();
        assert_eq!(requests, expected);
    }

    // Only a futures request by a local symbol and a trading class has classless requests
    #[rstest]
    #[case::stock(SecurityType::Stock, "ESZ6", "ES")]
    #[case::no_local_symbol(SecurityType::Future, "", "ES")]
    #[case::no_trading_class(SecurityType::Future, "ESZ6", "")]
    fn test_futures_classless_requests_need_a_classed_future(
        #[case] security_type: SecurityType,
        #[case] local_symbol: &str,
        #[case] trading_class: &str,
    ) {
        let contract = Contract {
            security_type: Some(security_type),
            exchange: Exchange::from("CME"),
            local_symbol: local_symbol.to_string(),
            trading_class: trading_class.to_string(),
            last_trade_date_or_contract_month: "202612".parse().ok(),
            ..Default::default()
        };

        assert_eq!(
            futures_classless_requests(&contract),
            Vec::<Contract>::new()
        );
    }

    #[rstest]
    #[case::monthly_call("HSI25600L6", OptionRight::Call)]
    #[case::monthly_put("HSI25600X6", OptionRight::Put)]
    #[case::weekly("HSI25100L6W04", OptionRight::Call)]
    fn test_hkfe_index_option_id_maps_to_futures_option_request(
        #[case] local_symbol: &str,
        #[case] right: OptionRight,
    ) {
        let symbology = Symbology::new(SymbologyMethod::Simplified);
        let contract = Contract {
            symbol: Symbol::from("HSI"),
            security_type: Some(SecurityType::Option),
            exchange: Exchange::from("HKFE"),
            currency: Currency::from("HKD"),
            local_symbol: local_symbol.to_string(),
            trading_class: "HSI".to_string(),
            right: Some(right),
            ..Default::default()
        };

        let instrument_id = symbology
            .instrument_id(&contract, Some(Venue::from("HKFE")))
            .unwrap();
        let request = symbology.contract(instrument_id, Some("HKFE")).unwrap();

        assert_eq!(
            instrument_id,
            InstrumentId::from(format!("{local_symbol}.HKFE").as_str())
        );
        assert_eq!(request.security_type, Some(SecurityType::FuturesOption));
        assert_eq!(request.local_symbol, local_symbol);
        assert_eq!(request.exchange.as_str(), "HKFE");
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
                security_type: Some(SecurityType::Option),
                exchange: Exchange::from("SMART"),
                currency: Currency::from("USD"),
                local_symbol: symbol.to_string(),
                ..Default::default()
            }
        );
        assert_eq!(possible_exchanges_for_instrument(&instrument_id), ["SMART"]);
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
    #[case::cboe_mic("SPXW  261216C07100000.XCBO")]
    #[case::nasdaq_mic("IBIT  261209C00023000.XNAS")]
    fn test_occ_option_respects_exchange_override(#[case] value: &str) {
        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(InstrumentId::from(value), Some("CBOE"))
            .unwrap();

        assert_eq!(contract.security_type, Some(SecurityType::Option));
        assert_eq!(contract.exchange.as_str(), "CBOE");
    }

    #[rstest]
    fn test_opra_occ_option_default_contract_routes_to_smart() {
        let instrument_id = InstrumentId::from("SPY   240319P00511000.OPRA");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, Some(SecurityType::Option));
        assert_eq!(contract.exchange.as_str(), "SMART");
        assert!(contract.symbol.as_str().is_empty());
        assert_eq!(contract.currency.as_str(), "USD");
        assert_eq!(contract.local_symbol.as_str(), "SPY   240319P00511000");
        assert!(contract.last_trade_date_or_contract_month.is_none());
        assert!(contract.right.is_none());
        assert_eq!(contract.strike, None);
    }

    #[rstest]
    fn test_opra_occ_option_qualification_contract_uses_opt_smart() {
        let instrument_id = InstrumentId::from("SPY   240319P00511000.OPRA");
        let exchanges = possible_exchanges_for_venue(instrument_id.venue.as_str());

        assert_eq!(exchanges, vec!["SMART".to_string()]);

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(instrument_id, exchanges.first().map(String::as_str))
            .unwrap();

        assert_eq!(contract.security_type, Some(SecurityType::Option));
        assert_eq!(contract.exchange.as_str(), "SMART");
        assert!(contract.symbol.as_str().is_empty());
        assert_eq!(contract.currency.as_str(), "USD");
        assert_eq!(contract.local_symbol.as_str(), "SPY   240319P00511000");
        assert!(contract.last_trade_date_or_contract_month.is_none());
        assert!(contract.right.is_none());
        assert_eq!(contract.strike, None);
    }

    #[rstest]
    fn test_opra_raw_option_default_contract_routes_to_smart() {
        let instrument_id = InstrumentId::from("SPY   240319P00511000=OPT.OPRA");

        let contract = Symbology::new(SymbologyMethod::Raw)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, Some(SecurityType::Option));
        assert_eq!(contract.exchange.as_str(), "SMART");
        assert_eq!(contract.local_symbol.as_str(), "SPY   240319P00511000");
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

        assert_eq!(contract.security_type, Some(SecurityType::Option));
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

    // Several MICs list these exchanges, and the first MIC listing one is its venue
    #[rstest]
    #[case("CME", "XCME")]
    #[case("CBOT", "XCBT")]
    #[case("NYMEX", "XNYM")]
    #[case("NYBOT", "IFUS")]
    #[case("COMEX", "XCEC")]
    #[case("NASDAQ", "XNAS")]
    fn test_exchange_to_mic_venue_prefers_first_listing_mic(
        #[case] exchange: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(exchange_to_mic_venue(exchange).as_deref(), Some(expected));
    }

    #[rstest]
    fn test_exchange_to_mic_venue_ignores_smart_routing() {
        assert_eq!(exchange_to_mic_venue("SMART"), None);
    }

    #[rstest]
    #[case("EBS", "XSWX")]
    #[case("SWX", "XSWX")]
    #[case("ENEXT.BE", "XBRU")]
    #[case("TASE", "XTAE")]
    #[case("TWSE", "XTAI")]
    #[case::us_options_exchange("ISE", "XISX")]
    #[case::nyse_american("AMEX", "XASE")]
    #[case::toronto("TSE", "XTSE")]
    #[case::mexico_stocks("MEXI", "XMEX")]
    #[case::mexico_derivatives("MEXDER", "XEMD")]
    #[case::montreal_derivatives("CDE", "XMOD")]
    #[case::oslo("OSE", "XOSL")]
    #[case::osaka("OSE.JPN", "XOSE")]
    #[case::copenhagen("CPH", "XCSE")]
    #[case::helsinki("HEX", "XHEL")]
    #[case::dublin("ISED", "XDUB")]
    #[case::madrid("BM", "XMAD")]
    #[case::lisbon("BVL", "XLIS")]
    #[case::vienna("VSE", "XWBO")]
    #[case::frankfurt("FWB", "XFRA")]
    #[case::stuttgart("SWB", "XSTU")]
    #[case::euronext_paris_derivatives("MONEP", "XMON")]
    #[case::meff("MEFFRV", "XMRV")]
    fn test_exchange_to_mic_venue_maps_exchange_to_its_country_mic(
        #[case] exchange: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(exchange_to_mic_venue(exchange).as_deref(), Some(expected));
    }

    #[rstest]
    #[case("XBRU", vec!["ENEXT.BE"])]
    #[case("XTAI", vec!["TWSE"])]
    #[case("XTAE", vec!["TASE"])]
    #[case("XSWX", vec!["EBS", "SIX", "SWX"])]
    #[case("XISX", vec!["ISE"])]
    #[case::opra("OPRA", vec!["SMART"])]
    #[case::comex("XCEC", vec!["COMEX"])]
    #[case::globex("GLBX", vec!["CBOT", "CME", "NYBOT", "NYMEX"])]
    #[case::toronto("XTSE", vec!["TSE"])]
    #[case::mexico_stocks("XMEX", vec!["MEXI"])]
    #[case::montreal_derivatives("XMOD", vec!["CDE"])]
    fn test_possible_exchanges_for_venue_lists_only_its_exchanges(
        #[case] venue: &str,
        #[case] expected: Vec<&str>,
    ) {
        assert_eq!(possible_exchanges_for_venue(venue), expected);
    }

    // Every exchange the MIC table lists converts to a MIC whose requests go to that exchange,
    // and no exchange converts to GLBX, which only names CME Globex for input IDs
    #[rstest]
    fn test_mic_table_round_trips_every_exchange() {
        for (_, exchanges) in super::VENUE_MEMBER_EXCHANGES {
            for exchange in *exchanges {
                let mic = exchange_to_mic_venue(exchange).unwrap();

                assert_ne!(mic, "GLBX", "{exchange}");
                assert!(
                    possible_exchanges_for_venue(&mic).contains(&(*exchange).to_string()),
                    "{exchange} converts to {mic}, which does not request it"
                );
            }
        }
    }

    #[rstest]
    #[case("ESTX50", Some("XEUR"))]
    #[case("ESZ6", Some("XCME"))]
    #[case("NQZ6", None)]
    fn test_symbol_mic_venue_takes_longest_prefix(
        #[case] symbol: &str,
        #[case] expected: Option<&str>,
    ) {
        let contract = Contract {
            symbol: Symbol::from(symbol),
            ..Default::default()
        };

        for _ in 0..64 {
            let symbol_to_mic_venue = [
                ("E".to_string(), "XEUR".to_string()),
                ("ES".to_string(), "XCME".to_string()),
                ("ESTX".to_string(), "XEUR".to_string()),
            ]
            .into_iter()
            .collect();
            assert_eq!(
                symbol_mic_venue(&contract, &symbol_to_mic_venue).as_deref(),
                expected
            );
        }
    }

    #[rstest]
    fn test_instrument_id_to_ib_contract_parses_named_futures_symbol() {
        let instrument_id = InstrumentId::from("ESTX50 FESX 20240315.EUREX");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, Some(SecurityType::Future));
        assert_eq!(contract.exchange.as_str(), "EUREX");
        assert_eq!(contract.symbol.as_str(), "ESTX50");
        assert_eq!(contract.trading_class.as_str(), "FESX");
        assert_eq!(
            expiry_text(&contract.last_trade_date_or_contract_month),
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

        assert_eq!(contract.security_type, Some(SecurityType::Future));
        assert_eq!(contract.exchange.as_str(), "CBOT");
        assert_eq!(contract.local_symbol.as_str(), "YMM6");
        assert!(contract.symbol.as_str().is_empty());
        assert!(contract.last_trade_date_or_contract_month.is_none());
    }

    #[rstest]
    fn test_instrument_id_to_ib_contract_maps_mic_future_to_member_exchange() {
        let instrument_id = InstrumentId::from("OESXH6.XEUR");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .with_futures_year_digits(FuturesYearDigits::One)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, Some(SecurityType::Future));
        assert_eq!(contract.exchange.as_str(), "DTB");
        assert_eq!(contract.local_symbol.as_str(), "OESXH6");
        assert!(contract.symbol.as_str().is_empty());
        assert!(contract.last_trade_date_or_contract_month.is_none());
    }

    #[rstest]
    fn test_instrument_id_to_ib_contract_parses_futures_option_with_month_code_in_symbol() {
        let instrument_id = InstrumentId::from("YMM6 C45000.XCBT");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .with_futures_year_digits(FuturesYearDigits::One)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, Some(SecurityType::FuturesOption));
        assert_eq!(contract.exchange.as_str(), "CBOT");
        assert_eq!(contract.local_symbol.as_str(), "YMM6 C45000");
        assert!(contract.symbol.as_str().is_empty());
        assert!(contract.last_trade_date_or_contract_month.is_none());
        assert_eq!(contract.right, None);
        assert_eq!(contract.strike, None);
    }

    #[rstest]
    fn test_instrument_id_to_ib_contract_parses_ibcfd_cash_symbol() {
        let instrument_id = InstrumentId::from("EUR/USD.IBCFD");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, Some(SecurityType::CFD));
        assert_eq!(contract.exchange.as_str(), "SMART");
        assert_eq!(contract.symbol.as_str(), "EUR");
        assert_eq!(contract.currency.as_str(), "USD");
        assert_eq!(contract.local_symbol.as_str(), "EUR.USD");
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
            security_type: Some(security_type.clone()),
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
        assert_eq!(unresolved.security_type, Some(security_type));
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

        assert_eq!(contract.security_type, Some(SecurityType::Crypto));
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

        assert_eq!(contract.security_type, Some(SecurityType::Crypto));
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
            security_type: Some(SecurityType::Crypto),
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
            security_type: Some(SecurityType::Crypto),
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

        assert_eq!(contract.security_type, Some(SecurityType::Crypto));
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
            security_type: Some(SecurityType::Crypto),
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

        assert_eq!(contract.security_type, Some(SecurityType::ContinuousFuture));
        assert_eq!(contract.exchange.as_str(), "CME");
        assert_eq!(contract.symbol.as_str(), "ES");
    }

    #[rstest]
    fn test_instrument_id_to_ib_contract_parses_raw_stock_symbol() {
        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(InstrumentId::from("AAPL=STK.NASDAQ"), None)
            .unwrap();

        assert_eq!(contract.security_type, Some(SecurityType::Stock));
        assert_eq!(contract.exchange.as_str(), "SMART");
        assert_eq!(contract.primary_exchange.as_str(), "NASDAQ");
        assert_eq!(contract.local_symbol.as_str(), "AAPL");
        assert!(contract.symbol.as_str().is_empty());
    }

    // SMART routes orders and names no market. Only canonical OCC aliases may name it.
    #[rstest]
    #[case::stock("AAPL.SMART")]
    #[case::raw_stock("AAPL=STK.SMART")]
    #[case::raw_option("AAPL  261218C00350000=OPT.SMART")]
    #[case::index("^SPX.SMART")]
    #[case::bond("IBCID598796519=BOND.SMART")]
    fn test_id_on_smart_is_invalid(
        #[case] instrument_id: InstrumentId,
        #[values(SymbologyMethod::Simplified, SymbologyMethod::Raw)] method: SymbologyMethod,
    ) {
        let error = Symbology::new(method)
            .contract(instrument_id, None)
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!(
                "Invalid instrument ID {instrument_id}: SMART is the Interactive Brokers order router, not a venue. \
                 Use the market: the MIC of a stock's primary exchange, such as AAPL.XNAS, or its IB \
                 code, such as AAPL.NASDAQ; OPRA for a US option, such as \
                 AAPL  261218C00350000.OPRA; the listing exchange for other contracts. These route orders \
                 by SMART where IB offers it. A venue of another exchange routes orders to that exchange, \
                 and the `exchange` order parameter overrides routing per order"
            )
        );
    }

    // A stock routed by SMART takes its primary exchange as its venue, and one that names none
    // gets no ID rather than one on SMART
    #[rstest]
    #[case::primary("NASDAQ", Some("AAPL.NASDAQ"))]
    #[case::no_primary("", None)]
    fn test_smart_stock_contract_takes_primary_exchange_venue(
        #[case] primary_exchange: &str,
        #[case] expected: Option<&str>,
        #[values(SymbologyMethod::Simplified, SymbologyMethod::Raw)] method: SymbologyMethod,
    ) {
        let contract = Contract {
            contract_id: 265_598,
            symbol: Symbol::from("AAPL"),
            security_type: Some(SecurityType::Stock),
            exchange: Exchange::from("SMART"),
            primary_exchange: Exchange::from(primary_exchange),
            local_symbol: "AAPL".to_string(),
            ..Default::default()
        };

        let symbology = Symbology::new(method);
        let from_contract = symbology.instrument_id(&contract, None);
        let with_venue = symbology.instrument_id(&contract, Some(Venue::from("SMART")));

        let expected = expected.map(|id| match method {
            SymbologyMethod::Simplified => InstrumentId::from(id),
            SymbologyMethod::Raw => InstrumentId::from(id.replace('.', "=STK.").as_str()),
        });
        assert_eq!(from_contract.ok(), expected);
        assert_eq!(
            with_venue.unwrap_err().to_string(),
            "IB STK contract 265598 (AAPL) names no listing exchange, and SMART is the order router, not a venue"
        );
    }

    #[rstest]
    fn test_instrument_id_to_ib_contract_parses_raw_forex_symbol() {
        let instrument_id = InstrumentId::from("EUR.USD=CASH.IDEALPRO");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(instrument_id, None)
            .unwrap();

        assert_eq!(contract.security_type, Some(SecurityType::ForexPair));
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

        assert_eq!(contract.security_type, Some(SecurityType::Future));
        assert_eq!(contract.exchange.as_str(), "CBOT");
        assert_eq!(contract.local_symbol.as_str(), "YMM6");
        assert!(contract.symbol.as_str().is_empty());
        assert!(contract.last_trade_date_or_contract_month.is_none());
    }

    fn share_class_stock() -> Contract {
        Contract {
            symbol: Symbol::from("BRK B"),
            security_type: Some(SecurityType::Stock),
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

    // IB names KRX stocks by code with a KOSPI (.KS) or KOSDAQ (.KQ) suffix in the local symbol,
    // and TSEJ stocks with a .T suffix, as paper TWS answered for 005930, 247540, and 7203 on
    // 2026-11-25
    #[rstest]
    #[case::kospi("005930", "005930.KS", "KRX", "KRW", "005930.KRX")]
    #[case::kosdaq("247540", "247540.KQ", "KRX", "KRW", "247540.KRX")]
    #[case::tsej("7203", "7203.T", "TSEJ", "JPY", "7203.TSEJ")]
    fn test_ib_contract_to_instrument_id_simplified_names_stock_by_code(
        #[case] symbol: &str,
        #[case] local_symbol: &str,
        #[case] primary_exchange: &str,
        #[case] currency: &str,
        #[case] expected: &str,
    ) {
        let contract = Contract {
            symbol: Symbol::from(symbol),
            security_type: Some(SecurityType::Stock),
            exchange: Exchange::from("SMART"),
            primary_exchange: Exchange::from(primary_exchange),
            currency: Currency::from(currency),
            local_symbol: local_symbol.to_string(),
            ..Default::default()
        };

        let instrument_id = Symbology::new(SymbologyMethod::Simplified)
            .instrument_id(&contract, Some(Venue::from(primary_exchange)))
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

        assert_eq!(contract.security_type, Some(SecurityType::Stock));
        assert_eq!(contract.symbol.as_str(), "BRK B");
        assert_eq!(contract.primary_exchange.as_str(), "NYSE");
    }

    #[rstest]
    fn test_instrument_id_to_ib_contract_default_stock_omits_local_symbol_and_currency() {
        let instrument_id = InstrumentId::from("IUSA.IBIS");

        let contract = Symbology::new(SymbologyMethod::Simplified)
            .contract(instrument_id, Some("IBIS"))
            .unwrap();

        assert_eq!(contract.security_type, Some(SecurityType::Stock));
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
            security_type: Some(SecurityType::Future),
            local_symbol: symbol.to_string(),
            last_trade_date_or_contract_month: expiry.parse().ok(),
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
        assert_eq!(contract.security_type, Some(SecurityType::Future));
        assert_eq!(contract.exchange.as_str(), "NYMEX");
        assert_eq!(contract.currency.as_str(), "USD");
        assert_eq!(
            expiry_text(&contract.last_trade_date_or_contract_month),
            "203001"
        );
        assert_eq!(contract.local_symbol, "CLF0");
        assert_eq!(contract.right, None);
        assert_eq!(contract.strike, None);

        let inbound = Symbology::new(method)
            .instrument_id(
                &Contract {
                    local_symbol: "CLF0".to_string(),
                    last_trade_date_or_contract_month: "20291219".parse().ok(),
                    ..contract
                },
                Some(Venue::from("XNYM")),
            )
            .unwrap();

        assert_eq!(inbound, instrument_id);
    }

    #[rstest]
    #[case("6EH26.XCME", "6EH6", "6E", SecurityType::Future, "202603", None, None)]
    #[case(
        "VXH26=FUT.CFE",
        "VXH6",
        "VX",
        SecurityType::Future,
        "202603",
        None,
        None
    )]
    #[case(
        "EW1F26 P5000.XCME",
        "EW1F6 P5000",
        "",
        SecurityType::FuturesOption,
        "",
        None,
        None
    )]
    fn test_two_digit_lookup_preserves_native_symbols(
        #[case] id: InstrumentId,
        #[case] native: &str,
        #[case] trading_class: &str,
        #[case] kind: SecurityType,
        #[case] month: &str,
        #[case] right: Option<OptionRight>,
        #[case] strike: Option<f64>,
    ) {
        let contract =
            instrument_id_to_contract(id, Some("CME"), FuturesYearDigits::Two, 2026, Some("USD"));
        assert_eq!(contract.symbol.as_str(), "");
        assert_eq!(contract.local_symbol, native);
        assert_eq!(contract.trading_class, trading_class);
        assert_eq!(contract.security_type, Some(kind));
        assert_eq!(contract.exchange.as_str(), "CME");
        assert_eq!(contract.currency.as_str(), "USD");
        assert_eq!(
            expiry_text(&contract.last_trade_date_or_contract_month),
            month
        );
        assert_eq!(contract.right, right);
        assert_eq!(contract.strike, strike);
    }

    #[rstest]
    #[case::future("HSIZ26.HKFE", "HKFE", "HSIZ6")]
    #[case::futures_option("ESZ26 P5000.XCME", "CME", "ESZ6 P5000")]
    fn test_two_digit_futures_request_without_known_currency_leaves_it_unset(
        #[case] id: InstrumentId,
        #[case] exchange: &str,
        #[case] native: &str,
    ) {
        let contract =
            instrument_id_to_contract(id, Some(exchange), FuturesYearDigits::Two, 2026, None);

        assert_eq!(contract.local_symbol, native);
        assert_eq!(contract.exchange.as_str(), exchange);
        assert_eq!(contract.currency.as_str(), "");
    }

    #[rstest]
    #[case::continuous_future("HSI.HKFE", "HKFE", None, SecurityType::ContinuousFuture, "")]
    #[case::continuous_future_known(
        "HSI.HKFE",
        "HKFE",
        Some("HKD"),
        SecurityType::ContinuousFuture,
        "HKD"
    )]
    #[case::index("^DAX.EUREX", "EUREX", None, SecurityType::Index, "")]
    #[case::futures_local_symbol("ESZ6.XCME", "CME", None, SecurityType::Future, "")]
    fn test_request_without_known_currency_leaves_it_to_ib(
        #[case] id: InstrumentId,
        #[case] exchange: &str,
        #[case] currency: Option<&str>,
        #[case] security_type: SecurityType,
        #[case] expected: &str,
    ) {
        let contract =
            instrument_id_to_contract(id, Some(exchange), FuturesYearDigits::One, 2026, currency);

        assert_eq!(contract.security_type, Some(security_type));
        assert_eq!(contract.exchange.as_str(), exchange);
        assert_eq!(contract.currency.as_str(), expected);
    }
}
