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

//! Blockchain network identities and optional connection endpoints.
//!
//! Presets use EIP-155 chain IDs. A network without a verified HyperSync endpoint has no default
//! HyperSync URL; callers can configure one without changing the network identity.

use std::{fmt::Display, str::FromStr, sync::Arc};

use serde::{Deserialize, Serialize};
use strum::{Display, EnumIter, EnumString};

use crate::types::Currency;

/// Represents different blockchain networks.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[non_exhaustive]
#[strum(ascii_case_insensitive)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(module = "nautilus_trader.model")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        frozen,
        eq,
        eq_int,
        module = "nautilus_trader.model",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE",
    )
)]
pub enum Blockchain {
    Abstract,
    Arbitrum,
    ArbitrumNova,
    ArbitrumSepolia,
    Aurora,
    Avalanche,
    Base,
    BaseSepolia,
    Berachain,
    BerachainBartio,
    Blast,
    BlastSepolia,
    Boba,
    Bsc,
    BscTestnet,
    Celo,
    Chiliz,
    CitreaTestnet,
    Curtis,
    Cyber,
    Darwinia,
    Ethereum,
    Fantom,
    Flare,
    Fraxtal,
    Fuji,
    GaladrielDevnet,
    Gnosis,
    GnosisChiado,
    HarmonyShard0,
    Holesky,
    Hyperliquid,
    Ink,
    Kroma,
    Linea,
    Lisk,
    Lukso,
    LuksoTestnet,
    Manta,
    Mantle,
    MegaethTestnet,
    Merlin,
    Metall2,
    Metis,
    Mode,
    MonadTestnet,
    MoonbaseAlpha,
    Moonbeam,
    Morph,
    MorphHolesky,
    Opbnb,
    Optimism,
    OptimismSepolia,
    Polygon,
    PolygonAmoy,
    PolygonZkEvm,
    Rootstock,
    Saakuru,
    Scroll,
    Sepolia,
    ShimmerEvm,
    Soneium,
    Sophon,
    SophonTestnet,
    Superseed,
    Unichain,
    UnichainSepolia,
    Xdc,
    XdcTestnet,
    Zeta,
    Zircuit,
    ZKsync,
    Zora,
}

/// Defines a blockchain with its unique identifiers and connection details for network interaction.
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.model", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.model")
)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Chain {
    /// The blockchain network type.
    pub name: Blockchain,
    /// The unique identifier for this blockchain.
    pub chain_id: u32,
    /// HyperSync endpoint, if one is configured for this network.
    pub hypersync_url: Option<String>,
    /// URL endpoint for the default RPC connection.
    pub rpc_url: Option<String>,
    /// The number of decimals for the native currency.
    pub native_currency_decimals: u8,
}

/// A thread-safe shared pointer to a `Chain`, enabling efficient reuse across multiple components.
pub type SharedChain = Arc<Chain>;

impl Chain {
    /// Creates a [`Chain`] with no RPC or HyperSync endpoint configured.
    #[must_use]
    pub fn new(name: Blockchain, chain_id: u32) -> Self {
        Self {
            chain_id,
            name,
            hypersync_url: None,
            rpc_url: None,
            native_currency_decimals: 18, // Default to 18 for EVM chains
        }
    }

    /// Sets the RPC URL endpoint.
    pub fn set_rpc_url(&mut self, rpc: String) {
        self.rpc_url = Some(rpc);
    }

    /// Returns the native currency for this blockchain.
    ///
    /// Native currencies are the base tokens used to pay gas fees on each chain.
    ///
    /// # Panics
    ///
    /// Panics if the native currency has not been defined for this blockchain.
    #[must_use]
    pub fn native_currency(&self) -> Currency {
        use crate::enums::CurrencyType;

        let (code, name) = match self.name {
            // Ethereum and Ethereum testnets
            Blockchain::Ethereum | Blockchain::Sepolia | Blockchain::Holesky => ("ETH", "Ethereum"),

            // Ethereum L2s that use ETH
            Blockchain::Arbitrum
            | Blockchain::ArbitrumNova
            | Blockchain::ArbitrumSepolia
            | Blockchain::Base
            | Blockchain::BaseSepolia
            | Blockchain::Optimism
            | Blockchain::OptimismSepolia
            | Blockchain::Blast
            | Blockchain::BlastSepolia
            | Blockchain::Scroll
            | Blockchain::Linea => ("ETH", "Ethereum"),
            Blockchain::Polygon | Blockchain::PolygonAmoy => ("POL", "Polygon"),
            Blockchain::Avalanche | Blockchain::Fuji => ("AVAX", "Avalanche"),
            Blockchain::Bsc | Blockchain::BscTestnet => ("BNB", "Binance Coin"),
            _ => panic!("Native currency not specified for chain {}", self.name),
        };

        Currency::new(
            code,
            self.native_currency_decimals,
            0,
            name,
            CurrencyType::Crypto,
        )
    }

    /// Returns a reference to the `Chain` corresponding to the given `chain_id`, or `None` if it is not found.
    #[must_use]
    #[allow(clippy::unreadable_literal, reason = "chain IDs")]
    pub fn from_chain_id(chain_id: u32) -> Option<&'static Self> {
        match chain_id {
            2741 => Some(&chains::ABSTRACT),
            42161 => Some(&chains::ARBITRUM),
            42170 => Some(&chains::ARBITRUM_NOVA),
            421614 => Some(&chains::ARBITRUM_SEPOLIA),
            1313161554 => Some(&chains::AURORA),
            43114 => Some(&chains::AVALANCHE),
            8453 => Some(&chains::BASE),
            84532 => Some(&chains::BASE_SEPOLIA),
            80094 => Some(&chains::BERACHAIN),
            80084 => Some(&chains::BERACHAIN_BARTIO),
            81457 => Some(&chains::BLAST),
            168587773 => Some(&chains::BLAST_SEPOLIA),
            288 => Some(&chains::BOBA),
            56 => Some(&chains::BSC),
            97 => Some(&chains::BSC_TESTNET),
            42220 => Some(&chains::CELO),
            88888 => Some(&chains::CHILIZ),
            5115 => Some(&chains::CITREA_TESTNET),
            33111 => Some(&chains::CURTIS),
            7560 => Some(&chains::CYBER),
            46 => Some(&chains::DARWINIA),
            1 => Some(&chains::ETHEREUM),
            250 => Some(&chains::FANTOM),
            14 => Some(&chains::FLARE),
            252 => Some(&chains::FRAXTAL),
            43113 => Some(&chains::FUJI),
            696969 => Some(&chains::GALADRIEL_DEVNET),
            100 => Some(&chains::GNOSIS),
            10200 => Some(&chains::GNOSIS_CHIADO),
            1666600000 => Some(&chains::HARMONY_SHARD_0),
            17000 => Some(&chains::HOLESKY),
            999 => Some(&chains::HYPERLIQUID),
            57073 => Some(&chains::INK),
            255 => Some(&chains::KROMA),
            59144 => Some(&chains::LINEA),
            1135 => Some(&chains::LISK),
            42 => Some(&chains::LUKSO),
            4201 => Some(&chains::LUKSO_TESTNET),
            169 => Some(&chains::MANTA),
            5000 => Some(&chains::MANTLE),
            6343 => Some(&chains::MEGAETH_TESTNET),
            4200 => Some(&chains::MERLIN),
            1750 => Some(&chains::METALL2),
            1088 => Some(&chains::METIS),
            34443 => Some(&chains::MODE),
            10143 => Some(&chains::MONAD_TESTNET),
            1287 => Some(&chains::MOONBASE_ALPHA),
            1284 => Some(&chains::MOONBEAM),
            2818 => Some(&chains::MORPH),
            2810 => Some(&chains::MORPH_HOLESKY),
            204 => Some(&chains::OPBNB),
            10 => Some(&chains::OPTIMISM),
            11155420 => Some(&chains::OPTIMISM_SEPOLIA),
            137 => Some(&chains::POLYGON),
            80002 => Some(&chains::POLYGON_AMOY),
            1101 => Some(&chains::POLYGON_ZKEVM),
            30 => Some(&chains::ROOTSTOCK),
            7225878 => Some(&chains::SAAKURU),
            534352 => Some(&chains::SCROLL),
            11155111 => Some(&chains::SEPOLIA),
            148 => Some(&chains::SHIMMER_EVM),
            1868 => Some(&chains::SONEIUM),
            50104 => Some(&chains::SOPHON),
            531050104 => Some(&chains::SOPHON_TESTNET),
            5330 => Some(&chains::SUPERSEDE),
            130 => Some(&chains::UNICHAIN),
            1301 => Some(&chains::UNICHAIN_SEPOLIA),
            50 => Some(&chains::XDC),
            51 => Some(&chains::XDC_TESTNET),
            7000 => Some(&chains::ZETA),
            48900 => Some(&chains::ZIRCUIT),
            324 => Some(&chains::ZKSYNC),
            7777777 => Some(&chains::ZORA),
            _ => None,
        }
    }

    /// Returns a reference to the `Chain` corresponding to the given chain name, or `None` if it is not found.
    ///
    /// String matching is case-insensitive.
    #[must_use]
    pub fn from_chain_name(chain_name: &str) -> Option<&'static Self> {
        let blockchain = Blockchain::from_str(chain_name).ok()?;

        match blockchain {
            Blockchain::Abstract => Some(&chains::ABSTRACT),
            Blockchain::Arbitrum => Some(&chains::ARBITRUM),
            Blockchain::ArbitrumNova => Some(&chains::ARBITRUM_NOVA),
            Blockchain::ArbitrumSepolia => Some(&chains::ARBITRUM_SEPOLIA),
            Blockchain::Aurora => Some(&chains::AURORA),
            Blockchain::Avalanche => Some(&chains::AVALANCHE),
            Blockchain::Base => Some(&chains::BASE),
            Blockchain::BaseSepolia => Some(&chains::BASE_SEPOLIA),
            Blockchain::Berachain => Some(&chains::BERACHAIN),
            Blockchain::BerachainBartio => Some(&chains::BERACHAIN_BARTIO),
            Blockchain::Blast => Some(&chains::BLAST),
            Blockchain::BlastSepolia => Some(&chains::BLAST_SEPOLIA),
            Blockchain::Boba => Some(&chains::BOBA),
            Blockchain::Bsc => Some(&chains::BSC),
            Blockchain::BscTestnet => Some(&chains::BSC_TESTNET),
            Blockchain::Celo => Some(&chains::CELO),
            Blockchain::Chiliz => Some(&chains::CHILIZ),
            Blockchain::CitreaTestnet => Some(&chains::CITREA_TESTNET),
            Blockchain::Curtis => Some(&chains::CURTIS),
            Blockchain::Cyber => Some(&chains::CYBER),
            Blockchain::Darwinia => Some(&chains::DARWINIA),
            Blockchain::Ethereum => Some(&chains::ETHEREUM),
            Blockchain::Fantom => Some(&chains::FANTOM),
            Blockchain::Flare => Some(&chains::FLARE),
            Blockchain::Fraxtal => Some(&chains::FRAXTAL),
            Blockchain::Fuji => Some(&chains::FUJI),
            Blockchain::GaladrielDevnet => Some(&chains::GALADRIEL_DEVNET),
            Blockchain::Gnosis => Some(&chains::GNOSIS),
            Blockchain::GnosisChiado => Some(&chains::GNOSIS_CHIADO),
            Blockchain::HarmonyShard0 => Some(&chains::HARMONY_SHARD_0),
            Blockchain::Holesky => Some(&chains::HOLESKY),
            Blockchain::Hyperliquid => Some(&chains::HYPERLIQUID),
            Blockchain::Ink => Some(&chains::INK),
            Blockchain::Kroma => Some(&chains::KROMA),
            Blockchain::Linea => Some(&chains::LINEA),
            Blockchain::Lisk => Some(&chains::LISK),
            Blockchain::Lukso => Some(&chains::LUKSO),
            Blockchain::LuksoTestnet => Some(&chains::LUKSO_TESTNET),
            Blockchain::Manta => Some(&chains::MANTA),
            Blockchain::Mantle => Some(&chains::MANTLE),
            Blockchain::MegaethTestnet => Some(&chains::MEGAETH_TESTNET),
            Blockchain::Merlin => Some(&chains::MERLIN),
            Blockchain::Metall2 => Some(&chains::METALL2),
            Blockchain::Metis => Some(&chains::METIS),
            Blockchain::Mode => Some(&chains::MODE),
            Blockchain::MonadTestnet => Some(&chains::MONAD_TESTNET),
            Blockchain::MoonbaseAlpha => Some(&chains::MOONBASE_ALPHA),
            Blockchain::Moonbeam => Some(&chains::MOONBEAM),
            Blockchain::Morph => Some(&chains::MORPH),
            Blockchain::MorphHolesky => Some(&chains::MORPH_HOLESKY),
            Blockchain::Opbnb => Some(&chains::OPBNB),
            Blockchain::Optimism => Some(&chains::OPTIMISM),
            Blockchain::OptimismSepolia => Some(&chains::OPTIMISM_SEPOLIA),
            Blockchain::Polygon => Some(&chains::POLYGON),
            Blockchain::PolygonAmoy => Some(&chains::POLYGON_AMOY),
            Blockchain::PolygonZkEvm => Some(&chains::POLYGON_ZKEVM),
            Blockchain::Rootstock => Some(&chains::ROOTSTOCK),
            Blockchain::Saakuru => Some(&chains::SAAKURU),
            Blockchain::Scroll => Some(&chains::SCROLL),
            Blockchain::Sepolia => Some(&chains::SEPOLIA),
            Blockchain::ShimmerEvm => Some(&chains::SHIMMER_EVM),
            Blockchain::Soneium => Some(&chains::SONEIUM),
            Blockchain::Sophon => Some(&chains::SOPHON),
            Blockchain::SophonTestnet => Some(&chains::SOPHON_TESTNET),
            Blockchain::Superseed => Some(&chains::SUPERSEDE),
            Blockchain::Unichain => Some(&chains::UNICHAIN),
            Blockchain::UnichainSepolia => Some(&chains::UNICHAIN_SEPOLIA),
            Blockchain::Xdc => Some(&chains::XDC),
            Blockchain::XdcTestnet => Some(&chains::XDC_TESTNET),
            Blockchain::Zeta => Some(&chains::ZETA),
            Blockchain::Zircuit => Some(&chains::ZIRCUIT),
            Blockchain::ZKsync => Some(&chains::ZKSYNC),
            Blockchain::Zora => Some(&chains::ZORA),
        }
    }
}

impl Display for Chain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Chain(name={}, id={})", self.name, self.chain_id)
    }
}

// Define a module to contain all the chain definitions.
#[allow(clippy::unreadable_literal, reason = "chain IDs")]
pub mod chains {
    use std::sync::LazyLock;

    use crate::defi::chain::{Blockchain, Chain};

    pub static ABSTRACT: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Abstract, 2741));
    pub static ARBITRUM: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Arbitrum, 42161));
    pub static ARBITRUM_NOVA: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::ArbitrumNova, 42170));
    pub static ARBITRUM_SEPOLIA: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::ArbitrumSepolia, 421614));
    pub static AURORA: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Aurora, 1313161554));
    pub static AVALANCHE: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Avalanche, 43114));
    pub static BASE: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::Base, 8453));
    pub static BASE_SEPOLIA: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::BaseSepolia, 84532));
    pub static BERACHAIN: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Berachain, 80094));
    pub static BERACHAIN_BARTIO: LazyLock<Chain> =
        LazyLock::new(|| Chain::new(Blockchain::BerachainBartio, 80084));
    pub static BLAST: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::Blast, 81457));
    pub static BLAST_SEPOLIA: LazyLock<Chain> =
        LazyLock::new(|| Chain::new(Blockchain::BlastSepolia, 168587773));
    pub static BOBA: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::Boba, 288));
    pub static BSC: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::Bsc, 56));
    pub static BSC_TESTNET: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::BscTestnet, 97));
    pub static CELO: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::Celo, 42220));
    pub static CHILIZ: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Chiliz, 88888));
    pub static CITREA_TESTNET: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::CitreaTestnet, 5115));
    pub static CURTIS: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Curtis, 33111));
    pub static CYBER: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::Cyber, 7560));
    pub static DARWINIA: LazyLock<Chain> = LazyLock::new(|| Chain::new(Blockchain::Darwinia, 46));
    pub static ETHEREUM: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Ethereum, 1));
    pub static FANTOM: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::Fantom, 250));
    pub static FLARE: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::Flare, 14));
    pub static FRAXTAL: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Fraxtal, 252));
    pub static FUJI: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::Fuji, 43113));
    pub static GALADRIEL_DEVNET: LazyLock<Chain> =
        LazyLock::new(|| Chain::new(Blockchain::GaladrielDevnet, 696969));
    pub static GNOSIS: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::Gnosis, 100));
    pub static GNOSIS_CHIADO: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::GnosisChiado, 10200));
    pub static HARMONY_SHARD_0: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::HarmonyShard0, 1666600000));
    pub static HOLESKY: LazyLock<Chain> = LazyLock::new(|| Chain::new(Blockchain::Holesky, 17000));
    pub static HYPERLIQUID: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Hyperliquid, 999));
    pub static INK: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::Ink, 57073));
    pub static KROMA: LazyLock<Chain> = LazyLock::new(|| Chain::new(Blockchain::Kroma, 255));
    pub static LINEA: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::Linea, 59144));
    pub static LISK: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::Lisk, 1135));
    pub static LUKSO: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::Lukso, 42));
    pub static LUKSO_TESTNET: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::LuksoTestnet, 4201));
    pub static MANTA: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::Manta, 169));
    pub static MANTLE: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Mantle, 5000));
    pub static MEGAETH_TESTNET: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::MegaethTestnet, 6343));
    pub static MERLIN: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Merlin, 4200));
    pub static METALL2: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Metall2, 1750));
    pub static METIS: LazyLock<Chain> = LazyLock::new(|| Chain::new(Blockchain::Metis, 1088));
    pub static MODE: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::Mode, 34443));
    pub static MONAD_TESTNET: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::MonadTestnet, 10143));
    pub static MOONBASE_ALPHA: LazyLock<Chain> =
        LazyLock::new(|| Chain::new(Blockchain::MoonbaseAlpha, 1287));
    pub static MOONBEAM: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Moonbeam, 1284));
    pub static MORPH: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::Morph, 2818));
    pub static MORPH_HOLESKY: LazyLock<Chain> =
        LazyLock::new(|| Chain::new(Blockchain::MorphHolesky, 2810));
    pub static OPBNB: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::Opbnb, 204));
    pub static OPTIMISM: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Optimism, 10));
    pub static OPTIMISM_SEPOLIA: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::OptimismSepolia, 11155420));
    pub static POLYGON: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Polygon, 137));
    pub static POLYGON_AMOY: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::PolygonAmoy, 80002));
    pub static POLYGON_ZKEVM: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::PolygonZkEvm, 1101));
    pub static ROOTSTOCK: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Rootstock, 30));
    pub static SAAKURU: LazyLock<Chain> =
        LazyLock::new(|| Chain::new(Blockchain::Saakuru, 7225878));
    pub static SCROLL: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Scroll, 534352));
    pub static SEPOLIA: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Sepolia, 11155111));
    pub static SHIMMER_EVM: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::ShimmerEvm, 148));
    pub static SONEIUM: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Soneium, 1868));
    pub static SOPHON: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Sophon, 50104));
    pub static SOPHON_TESTNET: LazyLock<Chain> =
        LazyLock::new(|| Chain::new(Blockchain::SophonTestnet, 531050104));
    pub static SUPERSEDE: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Superseed, 5330));
    pub static UNICHAIN: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Unichain, 130));
    pub static UNICHAIN_SEPOLIA: LazyLock<Chain> =
        LazyLock::new(|| Chain::new(Blockchain::UnichainSepolia, 1301));
    pub static XDC: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::Xdc, 50));
    pub static XDC_TESTNET: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::XdcTestnet, 51));
    pub static ZETA: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::Zeta, 7000));
    pub static ZIRCUIT: LazyLock<Chain> =
        LazyLock::new(|| hypersync_chain(Blockchain::Zircuit, 48900));
    pub static ZKSYNC: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::ZKsync, 324));
    pub static ZORA: LazyLock<Chain> = LazyLock::new(|| hypersync_chain(Blockchain::Zora, 7777777));

    fn hypersync_chain(name: Blockchain, chain_id: u32) -> Chain {
        let mut chain = Chain::new(name, chain_id);
        chain.hypersync_url = Some(format!("https://{chain_id}.hypersync.xyz"));
        chain
    }
}

#[cfg(test)]
#[allow(clippy::unreadable_literal, reason = "chain IDs")]
mod tests {
    use ahash::AHashSet;
    use rstest::rstest;
    use strum::IntoEnumIterator;

    use super::*;

    #[rstest]
    fn test_ethereum_chain() {
        let eth_chain = chains::ETHEREUM.clone();
        assert_eq!(eth_chain.to_string(), "Chain(name=Ethereum, id=1)");
        assert_eq!(eth_chain.name, Blockchain::Ethereum);
        assert_eq!(eth_chain.chain_id, 1);
        assert_eq!(
            eth_chain.hypersync_url.as_deref(),
            Some("https://1.hypersync.xyz")
        );

        // Test native currency
        let currency = eth_chain.native_currency();
        assert_eq!(currency.code, "ETH");
        assert_eq!(currency.precision, 18);
        assert_eq!(currency.name, "Ethereum");
    }

    #[rstest]
    fn test_arbitrum_chain() {
        let arbitrum_chain = chains::ARBITRUM.clone();
        assert_eq!(arbitrum_chain.to_string(), "Chain(name=Arbitrum, id=42161)");
        assert_eq!(arbitrum_chain.name, Blockchain::Arbitrum);
        assert_eq!(arbitrum_chain.chain_id, 42161);
        assert_eq!(
            arbitrum_chain.hypersync_url.as_deref(),
            Some("https://42161.hypersync.xyz")
        );

        // Test native currency (Arbitrum uses ETH)
        let currency = arbitrum_chain.native_currency();
        assert_eq!(currency.code, "ETH");
        assert_eq!(currency.precision, 18);
        assert_eq!(currency.name, "Ethereum");
    }

    #[rstest]
    fn test_chain_constructor() {
        let chain = Chain::new(Blockchain::Polygon, 137);

        assert_eq!(chain.name, Blockchain::Polygon);
        assert_eq!(chain.chain_id, 137);
        assert_eq!(chain.hypersync_url, None);
        assert!(chain.rpc_url.is_none());
        assert_eq!(chain.native_currency_decimals, 18);
    }

    #[rstest]
    fn test_chain_set_rpc_url() {
        let mut chain = Chain::new(Blockchain::Ethereum, 1);
        assert!(chain.rpc_url.is_none());

        let rpc_url = "https://mainnet.infura.io/v3/YOUR-PROJECT-ID".to_string();
        chain.set_rpc_url(rpc_url.clone());

        assert_eq!(chain.rpc_url, Some(rpc_url));
    }

    #[rstest]
    fn test_chain_from_chain_id_valid() {
        // Test some known chain IDs
        assert!(Chain::from_chain_id(1).is_some()); // Ethereum
        assert!(Chain::from_chain_id(137).is_some()); // Polygon
        assert!(Chain::from_chain_id(42161).is_some()); // Arbitrum
        assert!(Chain::from_chain_id(8453).is_some()); // Base

        // Verify specific chain
        let eth_chain = Chain::from_chain_id(1).unwrap();
        assert_eq!(eth_chain.name, Blockchain::Ethereum);
        assert_eq!(eth_chain.chain_id, 1);
    }

    // Sources: https://chainid.network/chains.json and
    // https://docs.envio.dev/docs/HyperSync/hypersync-supported-networks
    #[rstest]
    #[case(Blockchain::BerachainBartio, 80084, false)]
    #[case(Blockchain::BlastSepolia, 168587773, false)]
    #[case(Blockchain::Chiliz, 88888, true)]
    #[case(Blockchain::CitreaTestnet, 5115, true)]
    #[case(Blockchain::Darwinia, 46, false)]
    #[case(Blockchain::GaladrielDevnet, 696969, false)]
    #[case(Blockchain::Gnosis, 100, true)]
    #[case(Blockchain::Holesky, 17000, false)]
    #[case(Blockchain::Hyperliquid, 999, true)]
    #[case(Blockchain::Ink, 57073, true)]
    #[case(Blockchain::Kroma, 255, false)]
    #[case(Blockchain::Lisk, 1135, true)]
    #[case(Blockchain::MegaethTestnet, 6343, true)]
    #[case(Blockchain::Metall2, 1750, true)]
    #[case(Blockchain::Metis, 1088, false)]
    #[case(Blockchain::MonadTestnet, 10143, true)]
    #[case(Blockchain::MoonbaseAlpha, 1287, false)]
    #[case(Blockchain::Morph, 2818, true)]
    #[case(Blockchain::MorphHolesky, 2810, false)]
    #[case(Blockchain::Saakuru, 7225878, false)]
    #[case(Blockchain::Soneium, 1868, true)]
    #[case(Blockchain::Sophon, 50104, true)]
    #[case(Blockchain::SophonTestnet, 531050104, false)]
    #[case(Blockchain::Superseed, 5330, true)]
    #[case(Blockchain::Unichain, 130, true)]
    #[case(Blockchain::UnichainSepolia, 1301, false)]
    #[case(Blockchain::Xdc, 50, true)]
    #[case(Blockchain::XdcTestnet, 51, true)]
    #[case(Blockchain::Zircuit, 48900, true)]
    fn test_chain_ids_match_network_chain_ids(
        #[case] blockchain: Blockchain,
        #[case] id: u32,
        #[case] has_hypersync: bool,
    ) {
        let chain_by_name = Chain::from_chain_name(&blockchain.to_string()).unwrap();
        let chain_by_id = Chain::from_chain_id(id).unwrap();
        let hypersync_url = has_hypersync.then(|| format!("https://{id}.hypersync.xyz"));

        assert_eq!(chain_by_name.name, blockchain);
        assert_eq!(chain_by_name.chain_id, id);
        assert_eq!(chain_by_name.hypersync_url, hypersync_url);
        assert_eq!(chain_by_name.rpc_url, None);
        assert_eq!(chain_by_name.native_currency_decimals, 18);
        assert_eq!(chain_by_id, chain_by_name);
    }

    #[rstest]
    #[case(80085)]
    #[case(10300)]
    #[case(17001)]
    #[case(7978)]
    #[case(13337)]
    #[case(777)]
    #[case(11)]
    #[case(2358)]
    #[case(2710111)]
    #[case(1337)]
    #[case(1204)]
    #[case(139)]
    #[case(9997)]
    #[case(78600)]
    fn test_unverified_chain_ids_are_not_recognized(#[case] id: u32) {
        assert_eq!(Chain::from_chain_id(id), None);
    }

    #[rstest]
    #[case("GnosisTraces")]
    #[case("HyperliquidTemp")]
    #[case("HoleskyTokenTest")]
    #[case("InternalTestChain")]
    #[case("MonadTestnetBackup")]
    #[case("MevCommit")]
    #[case("PharosDevnet")]
    fn test_unverified_chain_names_are_not_recognized(#[case] name: &str) {
        assert_eq!(Chain::from_chain_name(name), None);
        assert!(Blockchain::from_str(name).is_err());
    }

    #[rstest]
    fn test_chain_presets_have_unique_ids_and_round_trip() {
        let mut ids = AHashSet::new();

        for blockchain in Blockchain::iter() {
            let chain = Chain::from_chain_name(&blockchain.to_string()).unwrap();

            assert!(
                ids.insert(chain.chain_id),
                "duplicate chain ID for {blockchain}"
            );
            assert_eq!(chain.name, blockchain);
            assert_eq!(Chain::from_chain_id(chain.chain_id), Some(chain));
        }
    }

    #[rstest]
    fn test_chain_from_chain_id_invalid() {
        // Test unknown chain ID
        assert!(Chain::from_chain_id(999_999).is_none());
        assert!(Chain::from_chain_id(0).is_none());
    }

    #[rstest]
    fn test_chain_from_chain_name_valid() {
        // Test some known chain names
        assert!(Chain::from_chain_name("Ethereum").is_some());
        assert!(Chain::from_chain_name("Polygon").is_some());
        assert!(Chain::from_chain_name("Arbitrum").is_some());
        assert!(Chain::from_chain_name("Base").is_some());

        // Verify specific chain
        let eth_chain = Chain::from_chain_name("Ethereum").unwrap();
        assert_eq!(eth_chain.name, Blockchain::Ethereum);
        assert_eq!(eth_chain.chain_id, 1);

        // Verify ArbitrumNova (compound name)
        let arbitrum_nova_chain = Chain::from_chain_name("ArbitrumNova").unwrap();
        assert_eq!(arbitrum_nova_chain.name, Blockchain::ArbitrumNova);
        assert_eq!(arbitrum_nova_chain.chain_id, 42170);

        // Verify BSC (abbreviated name)
        let bsc_chain = Chain::from_chain_name("Bsc").unwrap();
        assert_eq!(bsc_chain.name, Blockchain::Bsc);
        assert_eq!(bsc_chain.chain_id, 56);
    }

    #[rstest]
    fn test_chain_from_chain_name_invalid() {
        // Test unknown chain names
        assert!(Chain::from_chain_name("InvalidChain").is_none());
        assert!(Chain::from_chain_name("").is_none());
        assert!(Chain::from_chain_name("NonExistentNetwork").is_none());
    }

    #[rstest]
    fn test_chain_from_chain_name_case_sensitive() {
        // Test case sensitivity - should be case insensitive
        assert!(Chain::from_chain_name("Ethereum").is_some());
        assert!(Chain::from_chain_name("ethereum").is_some()); // lowercase
        assert!(Chain::from_chain_name("ETHEREUM").is_some()); // uppercase
        assert!(Chain::from_chain_name("EtHeReUm").is_some()); // mixed case

        assert!(Chain::from_chain_name("Arbitrum").is_some());
        assert!(Chain::from_chain_name("arbitrum").is_some()); // lowercase
    }

    #[rstest]
    fn test_chain_from_chain_name_consistency_with_id() {
        // Test that from_chain_name and from_chain_id return the same chain instances
        let chains_to_test = [
            ("Ethereum", 1),
            ("Polygon", 137),
            ("Arbitrum", 42161),
            ("Base", 8453),
            ("Optimism", 10),
            ("Avalanche", 43114),
            ("Fantom", 250),
            ("Bsc", 56),
        ];

        for (name, id) in chains_to_test {
            let chain_by_name =
                Chain::from_chain_name(name).unwrap_or_else(|| panic!("Chain {name} should exist"));
            let chain_by_id =
                Chain::from_chain_id(id).unwrap_or_else(|| panic!("Chain {name} should exist"));

            // Should return the same chain instance
            assert_eq!(chain_by_name.name, chain_by_id.name);
            assert_eq!(chain_by_name.chain_id, chain_by_id.chain_id);
            assert_eq!(chain_by_name.hypersync_url, chain_by_id.hypersync_url);
        }
    }
}
