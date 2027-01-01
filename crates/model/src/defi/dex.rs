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

use std::{borrow::Cow, fmt::Display, str::FromStr, sync::Arc};

use alloy_primitives::{Address, keccak256};
use nautilus_core::{
    correctness::{CorrectnessError, CorrectnessResultExt, FAILED},
    hex,
};
use serde::{Deserialize, Serialize};
use strum::{Display, EnumIter, EnumString};

use crate::{
    defi::{amm::Pool, chain::Chain, validation::validate_address},
    instruments::{Instrument, any::InstrumentAny, currency_pair::CurrencyPair},
    types::{fixed::FIXED_PRECISION, price::Price, quantity::Quantity},
};

/// Represents different types of Automated Market Makers (AMMs) in DeFi protocols.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    strum::Display,
    strum::EnumIter,
    strum::EnumString,
    Serialize,
    Deserialize,
)]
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
#[non_exhaustive]
pub enum AmmType {
    /// Constant Product Automated Market Maker.
    CPAMM,
    /// Concentrated Liquidity Automated Market Maker.
    CLAMM,
    /// Concentrated liquidity AMM **with hooks** (e.g. upcoming Uniswap v4).
    CLAMEnhanced,
    /// Specialized Constant-Sum AMM for low-volatility assets (Curve-style "`StableSwap`").
    StableSwap,
    /// AMM with customizable token weights (e.g., Balancer style).
    WeightedPool,
    /// Advanced pool type that can nest other pools (Balancer V3).
    ComposablePool,
}

/// Represents different types of decentralized exchanges (DEXes) supported by Nautilus.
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
pub enum DexType {
    AerodromeSlipstream,
    AerodromeV1,
    BalancerV2,
    BalancerV3,
    BaseSwapV2,
    BaseX,
    CamelotV3,
    CurveFinance,
    FluidDEX,
    MaverickV1,
    MaverickV2,
    PancakeSwapV3,
    SushiSwapV2,
    SushiSwapV3,
    UniswapV2,
    UniswapV3,
    UniswapV4,
}

impl DexType {
    /// Returns a reference to the `DexType` corresponding to the given dex name, or `None` if it is not found.
    #[must_use]
    pub fn from_dex_name(dex_name: &str) -> Option<Self> {
        Self::from_str(dex_name).ok()
    }
}

/// Represents a decentralized exchange (DEX) in a blockchain ecosystem.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.model", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.model")
)]
pub struct Dex {
    /// The blockchain network where this DEX operates.
    pub chain: Chain,
    /// The variant of the DEX protocol.
    pub name: DexType,
    /// The blockchain address of the DEX factory contract.
    pub factory: Address,
    /// The block number at which the DEX factory contract was deployed.
    pub factory_creation_block: u64,
    /// The event signature or identifier used to detect pool creation events.
    pub pool_created_event: Cow<'static, str>,
    // Optional Initialize event signature emitted when pool is initialized.
    pub initialize_event: Option<Cow<'static, str>>,
    /// The event signature or identifier used to detect swap events.
    pub swap_created_event: Cow<'static, str>,
    /// The event signature or identifier used to detect mint events.
    pub mint_created_event: Cow<'static, str>,
    /// The event signature or identifier used to detect burn events.
    pub burn_created_event: Cow<'static, str>,
    /// The event signature or identifier used to detect collect fee events.
    pub collect_created_event: Cow<'static, str>,
    // Optional Flash event signature emitted when flash loan occurs.
    pub flash_created_event: Option<Cow<'static, str>>,
    // Optional SetFeeProtocol event signature emitted when the protocol-fee config changes.
    pub fee_protocol_update_event: Option<Cow<'static, str>>,
    // Optional CollectProtocol event signature emitted when protocol fees are withdrawn.
    pub fee_protocol_collect_event: Option<Cow<'static, str>>,
    /// The type of automated market maker (AMM) algorithm used by this DEX.
    pub amm_type: AmmType,
    /// Collection of liquidity pools managed by this DEX.
    #[allow(dead_code)]
    pairs: Vec<Pool>,
}

/// A thread-safe shared pointer to a `Dex`, enabling efficient reuse across multiple components.
pub type SharedDex = Arc<Dex>;

impl Dex {
    /// Creates a new [`Dex`] instance with the specified properties.
    ///
    /// # Panics
    ///
    /// Panics if the provided factory address is invalid.
    #[must_use]
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        chain: Chain,
        name: DexType,
        factory: &str,
        factory_creation_block: u64,
        amm_type: AmmType,
        pool_created_event: &str,
        swap_event: &str,
        mint_event: &str,
        burn_event: &str,
        collect_event: &str,
    ) -> Self {
        let factory_address = match validate_address(factory) {
            Ok(address) => address,
            Err(e) => panic!(
                "Invalid factory address for DEX {name} on chain {chain} for factory address {factory}: {e}"
            ),
        };

        Self {
            chain,
            name,
            factory: factory_address,
            factory_creation_block,
            pool_created_event: encode_event_signature(pool_created_event),
            initialize_event: None,
            swap_created_event: encode_event_signature(swap_event),
            mint_created_event: encode_event_signature(mint_event),
            burn_created_event: encode_event_signature(burn_event),
            collect_created_event: encode_event_signature(collect_event),
            flash_created_event: None,
            fee_protocol_update_event: None,
            fee_protocol_collect_event: None,
            amm_type,
            pairs: vec![],
        }
    }

    /// Returns a unique identifier for this DEX, combining chain and protocol name.
    #[must_use]
    pub fn id(&self) -> String {
        format!("{}:{}", self.chain.name, self.name)
    }

    /// Sets the pool initialization event signature by hashing and encoding the provided event string.
    pub fn set_initialize_event(&mut self, event: &str) {
        self.initialize_event = Some(encode_event_signature(event));
    }

    /// Sets the flash loan event signature by hashing and encoding the provided event string.
    pub fn set_flash_event(&mut self, event: &str) {
        self.flash_created_event = Some(encode_event_signature(event));
    }

    /// Sets the protocol-fee change event signature by hashing and encoding the provided event string.
    pub fn set_fee_protocol_update_event(&mut self, event: &str) {
        self.fee_protocol_update_event = Some(encode_event_signature(event));
    }

    /// Sets the protocol-fee withdrawal event signature by hashing and encoding the provided event string.
    pub fn set_fee_protocol_collect_event(&mut self, event: &str) {
        self.fee_protocol_collect_event = Some(encode_event_signature(event));
    }
}

fn encode_event_signature(event: &str) -> Cow<'static, str> {
    hex::encode_prefixed(keccak256(event.as_bytes())).into()
}

impl Display for Dex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Dex(chain={}, name={})", self.chain, self.name)
    }
}

impl TryFrom<&Pool> for CurrencyPair {
    type Error = CorrectnessError;

    fn try_from(p: &Pool) -> Result<Self, Self::Error> {
        let base_token = p.get_base_token();
        let quote_token = p.get_quote_token();
        let size_precision = base_token.decimals.min(FIXED_PRECISION);
        let price_precision = quote_token.decimals.min(FIXED_PRECISION);

        let price_increment =
            Price::from_mantissa_exponent(1, -price_precision.cast_signed(), price_precision);
        let size_increment =
            Quantity::from_mantissa_exponent(1, -size_precision.cast_signed(), size_precision);
        let base_currency = base_token.currency()?;
        let quote_currency = quote_token.currency()?;
        let pair = Self::builder()
            .instrument_id(p.instrument_id)
            .raw_symbol(p.instrument_id.symbol)
            .base_currency(base_currency)
            .quote_currency(quote_currency)
            .price_precision(price_precision)
            .size_precision(size_precision)
            .price_increment(price_increment)
            .size_increment(size_increment)
            .ts_event(p.ts_event)
            .ts_init(p.ts_init)
            .build()?;

        Ok(pair)
    }
}

impl From<Pool> for CurrencyPair {
    fn from(p: Pool) -> Self {
        Self::try_from(&p).expect_display(FAILED)
    }
}

impl From<Pool> for InstrumentAny {
    fn from(p: Pool) -> Self {
        CurrencyPair::from(p).into_any()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use alloy_primitives::Address;
    use nautilus_core::correctness::CorrectnessError;
    use rstest::{fixture, rstest};

    use super::{CurrencyPair, DexType};
    use crate::{
        defi::{
            Pool, SharedPool,
            stubs::{rain_pool, uniswap_v3},
        },
        enums::CurrencyType,
        types::{Price, Quantity, currency::Currency, fixed::FIXED_PRECISION},
    };

    #[fixture]
    fn currency_pool(rain_pool: SharedPool) -> Pool {
        static NEXT_ADDRESS: AtomicU32 = AtomicU32::new(1);
        let mut pool = (*rain_pool).clone();
        for token in [&mut pool.token0, &mut pool.token1] {
            let mut address = [0xfa; 20];
            address[16..]
                .copy_from_slice(&NEXT_ADDRESS.fetch_add(1, Ordering::Relaxed).to_be_bytes());
            token.address = Address::from(address);
        }

        pool
    }

    #[rstest]
    fn test_dex_type_from_dex_name_valid() {
        // Test some known DEX names
        assert!(DexType::from_dex_name("UniswapV3").is_some());
        assert!(DexType::from_dex_name("SushiSwapV2").is_some());
        assert!(DexType::from_dex_name("BalancerV2").is_some());
        assert!(DexType::from_dex_name("CamelotV3").is_some());

        // Verify specific DEX type
        let uniswap_v3 = DexType::from_dex_name("UniswapV3").unwrap();
        assert_eq!(uniswap_v3, DexType::UniswapV3);

        // Verify compound names
        let aerodrome_slipstream = DexType::from_dex_name("AerodromeSlipstream").unwrap();
        assert_eq!(aerodrome_slipstream, DexType::AerodromeSlipstream);

        // Verify specialized names
        let fluid_dex = DexType::from_dex_name("FluidDEX").unwrap();
        assert_eq!(fluid_dex, DexType::FluidDEX);
    }

    #[rstest]
    fn test_dex_type_from_dex_name_invalid() {
        // Test unknown DEX names
        assert!(DexType::from_dex_name("InvalidDEX").is_none());
        assert!(DexType::from_dex_name("").is_none());
        assert!(DexType::from_dex_name("NonExistentDEX").is_none());
    }

    #[rstest]
    fn test_dex_type_from_dex_name_case_sensitive() {
        // Test case sensitivity - should be case sensitive
        assert!(DexType::from_dex_name("UniswapV3").is_some());
        assert!(DexType::from_dex_name("uniswapv3").is_none()); // lowercase
        assert!(DexType::from_dex_name("UNISWAPV3").is_none()); // uppercase
        assert!(DexType::from_dex_name("UniSwapV3").is_none()); // mixed case

        assert!(DexType::from_dex_name("SushiSwapV2").is_some());
        assert!(DexType::from_dex_name("sushiswapv2").is_none()); // lowercase
    }

    #[rstest]
    fn test_dex_type_all_variants_mappable() {
        // Test that all DEX variants can be mapped from their string representation
        let all_dex_names = vec![
            "AerodromeSlipstream",
            "AerodromeV1",
            "BalancerV2",
            "BalancerV3",
            "BaseSwapV2",
            "BaseX",
            "CamelotV3",
            "CurveFinance",
            "FluidDEX",
            "MaverickV1",
            "MaverickV2",
            "PancakeSwapV3",
            "SushiSwapV2",
            "SushiSwapV3",
            "UniswapV2",
            "UniswapV3",
            "UniswapV4",
        ];

        for dex_name in all_dex_names {
            assert!(
                DexType::from_dex_name(dex_name).is_some(),
                "DEX name '{dex_name}' should be valid but was not found",
            );
        }
    }

    #[rstest]
    fn test_dex_type_display() {
        // Test that DexType variants display correctly (using strum::Display)
        assert_eq!(DexType::UniswapV3.to_string(), "UniswapV3");
        assert_eq!(DexType::SushiSwapV2.to_string(), "SushiSwapV2");
        assert_eq!(
            DexType::AerodromeSlipstream.to_string(),
            "AerodromeSlipstream"
        );
        assert_eq!(DexType::FluidDEX.to_string(), "FluidDEX");
    }

    #[rstest]
    #[case(0, 6, 0, 6)]
    #[case(6, FIXED_PRECISION, 6, FIXED_PRECISION)]
    #[case(FIXED_PRECISION, 0, FIXED_PRECISION, 0)]
    #[case(
        FIXED_PRECISION + 1,
        FIXED_PRECISION + 2,
        FIXED_PRECISION,
        FIXED_PRECISION
    )]
    fn test_pool_to_currency_pair_constructs_exact_increments(
        #[case] size_precision: u8,
        #[case] price_precision: u8,
        #[case] expected_size_precision: u8,
        #[case] expected_price_precision: u8,
        currency_pool: Pool,
    ) {
        let mut pool = currency_pool;
        pool.token0.symbol = format!("BASE{size_precision}");
        pool.token1.symbol = format!("QUOTE{price_precision}");
        pool.token0.decimals = size_precision;
        pool.token1.decimals = price_precision;

        let expected_id = pool.instrument_id;
        let expected_ts_event = pool.ts_event;
        let expected_ts_init = pool.ts_init;
        let expected_base_code = format!(
            "{}@{}",
            pool.get_base_token().symbol,
            pool.get_base_token().chain.name.to_string().to_uppercase()
        );
        let expected_quote_code = format!(
            "{}@{}",
            pool.get_quote_token().symbol,
            pool.get_quote_token().chain.name.to_string().to_uppercase()
        );
        let pair = CurrencyPair::from(pool);
        let price_scale_exponent = u32::from(FIXED_PRECISION - expected_price_precision);
        let size_scale_exponent = u32::from(FIXED_PRECISION - expected_size_precision);

        assert_eq!(pair.id, expected_id);
        assert_eq!(pair.raw_symbol, expected_id.symbol);
        assert_eq!(pair.base_currency.code, expected_base_code);
        assert_eq!(pair.base_currency.precision, size_precision);
        assert_eq!(pair.quote_currency.code, expected_quote_code);
        assert_eq!(pair.quote_currency.precision, price_precision);
        assert_eq!(pair.price_precision, expected_price_precision);
        assert_eq!(pair.size_precision, expected_size_precision);
        assert_eq!(
            pair.price_increment.raw(),
            10_i128.pow(price_scale_exponent)
        );
        assert_eq!(pair.price_increment.precision, expected_price_precision);
        assert_eq!(pair.size_increment.raw(), 10_u128.pow(size_scale_exponent));
        assert_eq!(pair.size_increment.precision, expected_size_precision);
        assert_eq!(pair.ts_event, expected_ts_event);
        assert_eq!(pair.ts_init, expected_ts_init);
    }

    #[rstest]
    fn test_pool_to_currency_pair_orients_inverted_pool_by_token_priority(currency_pool: Pool) {
        let mut pool = currency_pool;

        let chain = std::sync::Arc::new(crate::defi::Chain::new(
            crate::defi::Blockchain::GaladrielDevnet,
            812_330,
        ));

        pool.token0.chain = std::sync::Arc::clone(&chain);
        pool.token1.chain = chain;
        pool.token0.symbol = "USDC".to_string();
        pool.token0.name = "USD Coin".to_string();
        pool.token0.decimals = 6;
        pool.token1.symbol = "WETH".to_string();
        pool.token1.name = "Wrapped Ether".to_string();
        pool.token1.decimals = 8;
        assert!(pool.is_base_quote_inverted());

        let expected_base_code = format!(
            "{}@{}",
            pool.get_base_token().symbol,
            pool.get_base_token().chain.name.to_string().to_uppercase()
        );
        let expected_quote_code = format!(
            "{}@{}",
            pool.get_quote_token().symbol,
            pool.get_quote_token().chain.name.to_string().to_uppercase()
        );
        let pair = CurrencyPair::from(pool);

        assert_eq!(pair.base_currency.code, expected_base_code);
        assert_eq!(pair.base_currency.name, "Wrapped Ether");
        assert_eq!(pair.base_currency.precision, 8);
        assert_eq!(pair.quote_currency.code, expected_quote_code);
        assert_eq!(pair.quote_currency.name, "USD Coin");
        assert_eq!(pair.quote_currency.precision, 6);
        assert_eq!(pair.size_precision, 8);
        assert_eq!(pair.price_precision, 6);
        assert_eq!(pair.size_increment, Quantity::from("0.00000001"));
        assert_eq!(pair.price_increment, Price::from("0.000001"));
    }

    #[rstest]
    fn test_pool_to_currency_pair_registers_token_currencies(currency_pool: Pool) {
        let mut pool = currency_pool;
        pool.token0.symbol = "ENG444BASE".to_string();
        pool.token0.name = "ENG-444 Base Token".to_string();
        pool.token0.decimals = 8;
        pool.token1.symbol = "ENG444QUOTE".to_string();
        pool.token1.name = "ENG-444 Quote Token".to_string();
        pool.token1.decimals = 6;

        let base_code = format!(
            "{}@{}",
            pool.token0.symbol,
            pool.token0.chain.name.to_string().to_uppercase()
        );
        let quote_code = format!(
            "{}@{}",
            pool.token1.symbol,
            pool.token1.chain.name.to_string().to_uppercase()
        );
        let _ = CurrencyPair::from(pool);

        let base = Currency::try_from_str(&base_code).unwrap();
        let quote = Currency::try_from_str(&quote_code).unwrap();
        assert_eq!(base.code, base_code);
        assert_eq!(base.precision, 8);
        assert_eq!(base.iso4217, 0);
        assert_eq!(base.name, "ENG-444 Base Token");
        assert_eq!(base.currency_type, CurrencyType::Crypto);
        assert_eq!(quote.code, quote_code);
        assert_eq!(quote.precision, 6);
        assert_eq!(quote.iso4217, 0);
        assert_eq!(quote.name, "ENG-444 Quote Token");
        assert_eq!(quote.currency_type, CurrencyType::Crypto);
    }

    #[rstest]
    fn test_pool_to_currency_pair_rejects_invalid_token_metadata(rain_pool: SharedPool) {
        let mut missing_symbol = (*rain_pool).clone();
        missing_symbol.token0.symbol.clear();
        let mut blank_symbol = (*rain_pool).clone();
        blank_symbol.token0.symbol = "  ".to_string();
        let mut missing_name = (*rain_pool).clone();
        missing_name.token0.name.clear();

        let missing_symbol_result = CurrencyPair::try_from(&missing_symbol);
        let blank_symbol_result = CurrencyPair::try_from(&blank_symbol);
        let missing_name_result = CurrencyPair::try_from(&missing_name);

        assert_eq!(
            missing_symbol_result.unwrap_err(),
            CorrectnessError::EmptyString {
                param: "symbol".to_string(),
            }
        );
        assert_eq!(
            blank_symbol_result.unwrap_err(),
            CorrectnessError::WhitespaceString {
                param: "symbol".to_string(),
            }
        );
        assert_eq!(
            missing_name_result.unwrap_err(),
            CorrectnessError::EmptyString {
                param: "name".to_string(),
            }
        );
    }

    #[rstest]
    fn test_optional_event_setters_store_their_own_signature() {
        let mut dex = (*uniswap_v3()).clone();
        dex.set_initialize_event("Initialize(uint160,int24)");
        dex.set_flash_event("Flash(address,address,uint256,uint256,uint256,uint256)");
        dex.set_fee_protocol_update_event("SetFeeProtocol(uint8,uint8,uint8,uint8)");
        dex.set_fee_protocol_collect_event("CollectProtocol(address,address,uint128,uint128)");

        assert_eq!(
            [
                dex.initialize_event.as_deref(),
                dex.flash_created_event.as_deref(),
                dex.fee_protocol_update_event.as_deref(),
                dex.fee_protocol_collect_event.as_deref(),
            ],
            [
                Some("0x98636036cb66a9c19a37435efc1e90142190214e8abeb821bdba3f2990dd4c95"),
                Some("0xbdbdb71d7860376ba52b25a5028beea23581364a40522f6bcfb86bb1f2dca633"),
                Some("0x973d8d92bb299f4af6ce49b52a8adb85ae46b9f214c4c4fc06ac77401237b133"),
                Some("0x596b573906218d3411850b26a6b437d6c4522fdb43d2d2386263f86d50b8b151"),
            ]
        );
    }
}
