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

//! Mapping between Aperiodic provider symbols and native instrument IDs.

use std::sync::LazyLock;

use nautilus_model::identifiers::InstrumentId;

const MAPPINGS: [(&str, &str, &str); 6] = [
    (
        "binance-futures",
        "perpetual-BTC-USDT:USDT",
        "BTCUSDT-PERP.BINANCE",
    ),
    (
        "binance-futures",
        "perpetual-TSLA-USDT:USDT",
        "TSLAUSDT-PERP.BINANCE",
    ),
    ("okx-perps", "perpetual-BTC-USDT:USDT", "BTC-USDT-SWAP.OKX"),
    (
        "okx-perps",
        "perpetual-TSLA-USDT:USDT",
        "TSLA-USDT-SWAP.OKX",
    ),
    (
        "hyperliquid-perps",
        "perpetual-BTC-USDC:USDC",
        "BTC-USD-PERP.HYPERLIQUID",
    ),
    (
        "hyperliquid-perps",
        "perpetual-XYZ:TSLA-USDC:USDC",
        "xyz:TSLA-USD-PERP.HYPERLIQUID",
    ),
];

static IDS: LazyLock<[InstrumentId; MAPPINGS.len()]> =
    LazyLock::new(|| MAPPINGS.map(|(_, _, id)| InstrumentId::from(id)));

/// A verified native mapping for a provider instrument.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AperiodicInstrument {
    /// Binance USD-M BTCUSDT linear perpetual.
    BinanceBtcUsdt,
    /// Binance USD-M tokenized Tesla perpetual.
    BinanceTslaUsdt,
    /// OKX BTC-USDT linear swap.
    OkxBtcUsdt,
    /// OKX TSLA-USDT linear swap.
    OkxTslaUsdt,
    /// Hyperliquid BTC perpetual.
    HyperliquidBtc,
    /// Hyperliquid XYZ dex Tesla perpetual.
    HyperliquidXyzTsla,
}

impl AperiodicInstrument {
    const ALL: [Self; MAPPINGS.len()] = [
        Self::BinanceBtcUsdt,
        Self::BinanceTslaUsdt,
        Self::OkxBtcUsdt,
        Self::OkxTslaUsdt,
        Self::HyperliquidBtc,
        Self::HyperliquidXyzTsla,
    ];

    /// Resolves an Aperiodic exchange name and Atlas symbol.
    ///
    /// # Errors
    ///
    /// Returns an error if the pair has no verified native mapping.
    pub fn from_provider(exchange: &str, symbol: &str) -> anyhow::Result<Self> {
        Self::find_provider(exchange, symbol)
            .ok_or_else(|| anyhow::anyhow!("Unsupported Aperiodic instrument: {exchange}/{symbol}"))
    }

    /// Resolves a native instrument ID.
    ///
    /// # Errors
    ///
    /// Returns an error if the ID has no verified Aperiodic mapping.
    pub fn from_instrument_id(id: InstrumentId) -> anyhow::Result<Self> {
        Self::ALL
            .into_iter()
            .find(|instrument| instrument.instrument_id() == id)
            .ok_or_else(|| anyhow::anyhow!("Unsupported Aperiodic instrument ID: {id}"))
    }

    /// Returns the exchange name and Atlas symbol used in Aperiodic requests.
    #[must_use]
    pub const fn provider_symbol(self) -> (&'static str, &'static str) {
        let (exchange, symbol, _) = MAPPINGS[self as usize];
        (exchange, symbol)
    }

    /// Returns the instrument's native Nautilus ID.
    #[must_use]
    pub fn instrument_id(self) -> InstrumentId {
        IDS[self as usize]
    }

    pub(crate) fn find_provider(exchange: &str, symbol: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|instrument| instrument.provider_symbol() == (exchange, symbol))
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("binance-futures", "perpetual-BTC-USDT:USDT", "BTCUSDT-PERP.BINANCE")]
    #[case("binance-futures", "perpetual-TSLA-USDT:USDT", "TSLAUSDT-PERP.BINANCE")]
    #[case("okx-perps", "perpetual-BTC-USDT:USDT", "BTC-USDT-SWAP.OKX")]
    #[case("okx-perps", "perpetual-TSLA-USDT:USDT", "TSLA-USDT-SWAP.OKX")]
    #[case(
        "hyperliquid-perps",
        "perpetual-BTC-USDC:USDC",
        "BTC-USD-PERP.HYPERLIQUID"
    )]
    #[case(
        "hyperliquid-perps",
        "perpetual-XYZ:TSLA-USDC:USDC",
        "xyz:TSLA-USD-PERP.HYPERLIQUID"
    )]
    fn test_instrument_round_trip(#[case] exchange: &str, #[case] symbol: &str, #[case] id: &str) {
        let provider = (exchange, symbol);
        let id = InstrumentId::from(id);
        let mapped = AperiodicInstrument::from_provider(provider.0, provider.1).unwrap();

        assert_eq!(mapped.instrument_id(), id);
        assert_eq!(
            AperiodicInstrument::from_instrument_id(id)
                .unwrap()
                .provider_symbol(),
            provider
        );
    }

    #[rstest]
    #[case("okx-perps", "perpetual-BTC-USD:BTC")]
    #[case("11", "perpetual-BTC-USDT:USDT")]
    #[case("binance-futures", "perpetual-ETH-USDT:USDT")]
    #[case("binance-futures", "perpetual-BTC-USDT:BTC")]
    #[case("binance-futures", "perpetual-btc-usdt:usdt")]
    fn test_rejects_unmapped_provider_instruments(#[case] exchange: &str, #[case] symbol: &str) {
        let err = AperiodicInstrument::from_provider(exchange, symbol).unwrap_err();

        assert_eq!(
            err.to_string(),
            format!("Unsupported Aperiodic instrument: {exchange}/{symbol}")
        );
    }

    #[rstest]
    #[case("BTCUSDT.BINANCE")]
    #[case("BTCUSDT-PERP.OKX")]
    #[case("BTCUSD-PERP.BINANCE")]
    #[case("ETHUSDT-PERP.BINANCE")]
    fn test_rejects_unmapped_instrument_ids(#[case] id: &str) {
        let err = AperiodicInstrument::from_instrument_id(InstrumentId::from(id)).unwrap_err();

        assert_eq!(
            err.to_string(),
            format!("Unsupported Aperiodic instrument ID: {id}")
        );
    }
}
