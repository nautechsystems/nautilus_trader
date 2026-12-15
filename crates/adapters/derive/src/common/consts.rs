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

//! Static constants for the Derive adapter.
//!
//! The v3 [action-signing reference](https://docs.derive.xyz/authentication/action-signing)
//! defines the EIP-712 domain separators, Action typehash, and Trade, Transfer, and Withdrawal
//! module addresses. The three modules have the same addresses on mainnet and testnet.
//! Per-instance order-signing overrides on [`crate::config::DeriveExecutionClientConfig`]
//! take precedence over the defaults.

use std::{sync::LazyLock, time::Duration};

use nautilus_model::identifiers::{ClientId, Venue};
use ustr::Ustr;

use crate::common::enums::DeriveEnvironment;

/// Venue identifier string.
pub const DERIVE: &str = "DERIVE";

/// Static venue instance.
pub static DERIVE_VENUE: LazyLock<Venue> = LazyLock::new(|| Venue::new(Ustr::from(DERIVE)));

/// Static client ID instance.
pub static DERIVE_CLIENT_ID: LazyLock<ClientId> =
    LazyLock::new(|| ClientId::new(Ustr::from(DERIVE)));

/// Referral code for order attribution (zero additional fees),
/// see the [Derive API reference](https://docs.derive.xyz/reference/api-broker) for details.
pub const DERIVE_NAUTILUS_REFERRAL_CODE: &str = "nautilus";

pub const REST_URL_MAINNET: &str = "https://api.derive.xyz/v3";
pub const REST_URL_TESTNET: &str = "https://testnet.api.derive.xyz/v3";
pub const WS_URL_MAINNET: &str = "wss://api.derive.xyz/v3/ws";
pub const WS_URL_TESTNET: &str = "wss://testnet.api.derive.xyz/v3/ws";

pub const DERIVE_TRADES_PAGE_SIZE: u32 = 1000;
pub const DERIVE_CANDLES_DEFAULT_LIMIT: usize = 1000;
pub const DERIVE_CANDLES_MAX_PAGES: usize = 100;

/// EIP-712 domain separator (Ethereum chain 1).
pub const DOMAIN_SEPARATOR_MAINNET: &str =
    "0xda616dfabb88681b08e1592820a41d55ddc62d68de110e327ae99d734506fe19";

/// EIP-712 domain separator (Sepolia chain 11155111).
pub const DOMAIN_SEPARATOR_TESTNET: &str =
    "0x24d674cd5f2b9d564691c51e9d88f649b99246a2244dd74ce27b96578d773e85";

/// EIP-712 action typehash, identical across networks in the v3 action-signing reference.
pub const ACTION_TYPEHASH: &str =
    "0x4d7a9f27c403ff9c0f19bce61d76d82f9aa29f8d6d4b0c5474607d9770d1af17";

/// Trade module contract address (mainnet).
pub const TRADE_MODULE_ADDRESS_MAINNET: &str = "0xB8D20c2B7a1Ad2EE33Bc50eF10876eD3035b5e7b";

/// Trade module contract address (testnet).
pub const TRADE_MODULE_ADDRESS_TESTNET: &str = TRADE_MODULE_ADDRESS_MAINNET;

/// Withdrawal module contract address (mainnet).
pub const WITHDRAW_MODULE_ADDRESS_MAINNET: &str = "0x9d0E8f5b25384C7310CB8C6aE32C8fbeb645d083";

/// Withdrawal module contract address (testnet).
pub const WITHDRAW_MODULE_ADDRESS_TESTNET: &str = WITHDRAW_MODULE_ADDRESS_MAINNET;

/// Transfer module contract address (mainnet).
pub const TRANSFER_MODULE_ADDRESS_MAINNET: &str = "0x01259207A40925b794C8ac320456F7F6c8FE2636";

/// Transfer module contract address (testnet).
pub const TRANSFER_MODULE_ADDRESS_TESTNET: &str = TRANSFER_MODULE_ADDRESS_MAINNET;

/// Deposit module contract address (mainnet).
pub const DEPOSIT_MODULE_ADDRESS_MAINNET: &str = "0x9B3FE5E5a3bcEa5df4E08c41Ce89C4e3Ff01Ace3";

/// Deposit module contract address (testnet).
pub const DEPOSIT_MODULE_ADDRESS_TESTNET: &str = "0x43223Db33AdA0575D2E100829543f8B04A37a1ec";

/// Returns the EIP-712 domain separator constant for the configured environment.
#[must_use]
pub const fn domain_separator_for(environment: DeriveEnvironment) -> &'static str {
    match environment {
        DeriveEnvironment::Mainnet => DOMAIN_SEPARATOR_MAINNET,
        DeriveEnvironment::Testnet => DOMAIN_SEPARATOR_TESTNET,
    }
}

/// Returns the Trade module contract address constant for the configured environment.
#[must_use]
pub const fn trade_module_address_for(environment: DeriveEnvironment) -> &'static str {
    match environment {
        DeriveEnvironment::Mainnet => TRADE_MODULE_ADDRESS_MAINNET,
        DeriveEnvironment::Testnet => TRADE_MODULE_ADDRESS_TESTNET,
    }
}

/// REST authentication header carrying the owner's EOA or multisig address.
pub const HEADER_DERIVE_WALLET: &str = "X-DeriveWallet";

/// REST authentication header carrying the signed timestamp.
pub const HEADER_DERIVE_TIMESTAMP: &str = "X-DeriveTimestamp";

/// REST authentication header carrying the session-key signature.
pub const HEADER_DERIVE_SIGNATURE: &str = "X-DeriveSignature";

/// Minimum signature TTL the adapter uses for self-custodial orders.
///
/// The v3 minimum order signature lifetime is ten seconds.
pub const MIN_SIGNATURE_TTL: Duration = Duration::from_secs(10);

/// Maximum signature TTL for ordinary orders.
pub const MAX_SIGNATURE_TTL: Duration = Duration::from_secs(120 * 24 * 60 * 60);

/// Signature TTL used for Derive trigger orders.
///
/// The 31-day lifetime stays below the v3 120-day maximum for non-MMP orders.
pub const TRIGGER_ORDER_SIGNATURE_TTL: Duration = Duration::from_secs(31 * 24 * 60 * 60);

/// Fixed-point scale used by all on-chain decimal fields (1e18).
pub const DECIMAL_SCALE: u128 = 1_000_000_000_000_000_000;

/// Maximum fractional precision accepted for v3 financial inputs.
pub const DECIMAL_PRECISION: u32 = 12;

pub const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
pub const HTTP_MAX_RETRIES: u32 = 3;
pub const HTTP_RETRY_DELAY_INITIAL_MS: u64 = 100;
pub const HTTP_RETRY_DELAY_MAX_MS: u64 = 5_000;

/// Default deadline for confirming cancel-on-disconnect through REST.
pub const CANCEL_ON_DISCONNECT_CONFIRMATION_TIMEOUT_SECS: u64 = 30;

/// Default timeout for blocking on account registration during execution
/// client `connect()`.
pub const DERIVE_ACCOUNT_REGISTRATION_TIMEOUT_SECS: f64 = 30.0;

pub const WS_HEARTBEAT_SECS: u64 = 30;
pub const WS_HEARTBEAT_TIMEOUT: Duration = Duration::from_mins(1);

pub const RECONNECT_BASE_BACKOFF: Duration = Duration::from_millis(250);
pub const RECONNECT_MAX_BACKOFF: Duration = Duration::from_secs(30);
pub const RECONNECT_JITTER_MS: u64 = 200;
pub const RECONNECT_BACKOFF_FACTOR: f64 = 2.0;
pub const RECONNECT_TIMEOUT: Duration = Duration::from_secs(15);

pub const WS_DISCONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum wait for a JSON-RPC response on the WebSocket transport before the
/// request outcome is treated as unknown, so a silent venue cannot hang
/// `connect()` or an order write. Matches [`HTTP_TIMEOUT`].
pub const WS_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn test_venue_constant() {
        assert_eq!(DERIVE_VENUE.as_str(), DERIVE);
    }

    #[rstest]
    fn test_url_constants_have_expected_schemes() {
        assert!(REST_URL_MAINNET.starts_with("https://"));
        assert!(REST_URL_TESTNET.starts_with("https://"));
        assert!(WS_URL_MAINNET.starts_with("wss://"));
        assert!(WS_URL_TESTNET.starts_with("wss://"));
    }

    #[rstest]
    fn test_decimal_scale_is_1e18() {
        assert_eq!(DECIMAL_SCALE, 10_u128.pow(18));
    }

    #[rstest]
    fn test_min_signature_ttl_is_ten_seconds() {
        assert_eq!(MIN_SIGNATURE_TTL, Duration::from_secs(10));
    }

    #[rstest]
    fn test_trigger_order_signature_ttl_is_thirty_one_days() {
        assert_eq!(
            TRIGGER_ORDER_SIGNATURE_TTL,
            Duration::from_secs(31 * 24 * 60 * 60),
        );
    }

    #[rstest]
    fn test_domain_separator_for_routes_per_environment() {
        assert_eq!(
            domain_separator_for(DeriveEnvironment::Mainnet),
            DOMAIN_SEPARATOR_MAINNET,
        );
        assert_eq!(
            domain_separator_for(DeriveEnvironment::Testnet),
            DOMAIN_SEPARATOR_TESTNET,
        );
    }

    #[rstest]
    fn test_trade_module_address_for_routes_per_environment() {
        assert_eq!(
            trade_module_address_for(DeriveEnvironment::Mainnet),
            TRADE_MODULE_ADDRESS_MAINNET,
        );
        assert_eq!(
            trade_module_address_for(DeriveEnvironment::Testnet),
            TRADE_MODULE_ADDRESS_TESTNET,
        );
    }

    #[rstest]
    fn test_transfer_and_withdrawal_modules_use_same_address_on_both_networks() {
        assert_eq!(
            TRANSFER_MODULE_ADDRESS_TESTNET,
            TRANSFER_MODULE_ADDRESS_MAINNET
        );
        assert_eq!(
            WITHDRAW_MODULE_ADDRESS_TESTNET,
            WITHDRAW_MODULE_ADDRESS_MAINNET
        );
    }
}
