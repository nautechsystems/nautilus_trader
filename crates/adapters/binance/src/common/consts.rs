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

//! Binance venue constants and API endpoints.

use std::{num::NonZeroU32, sync::LazyLock, time::Duration};

use nautilus_model::identifiers::{ClientId, Venue};
use nautilus_network::ratelimiter::quota::Quota;
use ustr::Ustr;

use super::enums::{BinanceRateLimitInterval, BinanceRateLimitType};

/// The Binance venue identifier string.
pub const BINANCE: &str = "BINANCE";

/// Static venue instance for Binance.
pub static BINANCE_VENUE: LazyLock<Venue> = LazyLock::new(|| Venue::new(Ustr::from(BINANCE)));

/// Static client ID instance for Binance.
pub static BINANCE_CLIENT_ID: LazyLock<ClientId> =
    LazyLock::new(|| ClientId::new(Ustr::from(BINANCE)));

/// Binance Link and Trade integration ID for Spot.
///
/// <https://developers.binance.com/docs/binance_link/link-and-trade>
pub const BINANCE_NAUTILUS_SPOT_BROKER_ID: &str = "TD67BGP9";

/// Binance Link and Trade integration ID for Futures.
///
/// <https://developers.binance.com/docs/binance_link/link-and-trade>
pub const BINANCE_NAUTILUS_FUTURES_BROKER_ID: &str = "aHRE4BCj";

/// Binance Spot API base URL (live exchange).
pub const BINANCE_SPOT_HTTP_URL: &str = "https://api.binance.com";

/// Binance US Spot API base URL.
pub const BINANCE_US_SPOT_HTTP_URL: &str = "https://api.binance.us";

/// Binance USD-M Futures API base URL (live exchange).
pub const BINANCE_FUTURES_USD_HTTP_URL: &str = "https://fapi.binance.com";

/// Binance COIN-M Futures API base URL (live exchange).
pub const BINANCE_FUTURES_COIN_HTTP_URL: &str = "https://dapi.binance.com";

/// Default WebSocket heartbeat interval in seconds.
///
/// Binance caps ping/pong frames at 5 per second, so this sits well inside the limit while keeping
/// the derived liveness window tight.
pub const BINANCE_WS_HEARTBEAT_SECS: u64 = 20;

/// Binance European Options API base URL (live exchange).
pub const BINANCE_OPTIONS_HTTP_URL: &str = "https://eapi.binance.com";

/// Binance Portfolio Margin API base URL (live exchange).
///
/// The Portfolio Margin General Info page documents only this production host; no PAPI testnet or
/// demo host exists. Testnet and demo environments must be rejected rather than redirected here
/// or to a standard Futures host.
///
/// <https://developers.binance.com/docs/derivatives/portfolio-margin/general-info>
pub const BINANCE_PAPI_HTTP_URL: &str = "https://papi.binance.com";

/// Binance European Options API base URL (testnet/demo).
pub const BINANCE_OPTIONS_TESTNET_HTTP_URL: &str = "https://testnet.binancefuture.com";

/// Binance Spot API base URL (testnet).
pub const BINANCE_SPOT_TESTNET_HTTP_URL: &str = "https://testnet.binance.vision";

/// Binance USD-M Futures API base URL (testnet).
pub const BINANCE_FUTURES_USD_TESTNET_HTTP_URL: &str = "https://testnet.binancefuture.com";

/// Binance COIN-M Futures API base URL (testnet).
pub const BINANCE_FUTURES_COIN_TESTNET_HTTP_URL: &str = "https://testnet.binancefuture.com";

/// Binance Spot API base URL (demo).
pub const BINANCE_SPOT_DEMO_HTTP_URL: &str = "https://demo-api.binance.com";

/// Binance USD-M Futures API base URL (demo).
pub const BINANCE_FUTURES_USD_DEMO_HTTP_URL: &str = "https://demo-fapi.binance.com";

/// Binance COIN-M Futures API base URL (demo).
pub const BINANCE_FUTURES_COIN_DEMO_HTTP_URL: &str = "https://demo-dapi.binance.com";

/// Binance Spot WebSocket base URL (live exchange).
pub const BINANCE_SPOT_WS_URL: &str = "wss://stream.binance.com:9443/ws";

/// Binance US Spot public WebSocket base URL.
pub const BINANCE_US_SPOT_WS_URL: &str = "wss://stream.binance.us:9443/ws";

/// Binance US Spot user data WebSocket root URL.
pub const BINANCE_US_SPOT_USER_WS_URL: &str = "wss://stream.binance.us:443";

/// Binance USD-M Futures WebSocket base URL (live exchange).
pub const BINANCE_FUTURES_USD_WS_URL: &str = "wss://fstream.binance.com/market/ws";

/// Binance USD-M Futures WebSocket public stream URL (live exchange, high-frequency book data).
pub const BINANCE_FUTURES_USD_WS_PUBLIC_URL: &str = "wss://fstream.binance.com/public/ws";

/// Binance USD-M Futures WebSocket private stream URL (live exchange).
pub const BINANCE_FUTURES_USD_WS_PRIVATE_URL: &str = "wss://fstream.binance.com/private/ws";

/// Binance COIN-M Futures WebSocket base URL (live exchange).
pub const BINANCE_FUTURES_COIN_WS_URL: &str = "wss://dstream.binance.com/ws";

/// Binance European Options WebSocket base URL (live exchange).
pub const BINANCE_OPTIONS_WS_URL: &str = "wss://nbstream.binance.com/eoptions";

/// Binance European Options WebSocket base URL (testnet/demo).
pub const BINANCE_OPTIONS_TESTNET_WS_URL: &str = "wss://fstream.binancefuture.com/market/ws";

/// Binance European Options WebSocket public stream URL (testnet/demo).
pub const BINANCE_OPTIONS_TESTNET_WS_PUBLIC_URL: &str = "wss://fstream.binancefuture.com/public/ws";

/// Binance European Options WebSocket private stream URL (testnet/demo).
pub const BINANCE_OPTIONS_TESTNET_WS_PRIVATE_URL: &str =
    "wss://fstream.binancefuture.com/private/ws";

/// Binance Spot SBE WebSocket stream URL (live exchange).
pub const BINANCE_SPOT_SBE_WS_URL: &str = "wss://stream-sbe.binance.com/ws";

/// Binance Spot SBE WebSocket stream URL (testnet).
pub const BINANCE_SPOT_SBE_WS_TESTNET_URL: &str = "wss://stream-sbe.testnet.binance.vision/ws";

/// Binance Spot SBE WebSocket stream URL (demo).
pub const BINANCE_SPOT_SBE_WS_DEMO_URL: &str = "wss://demo-stream-sbe.binance.com/ws";

/// Binance Spot SBE WebSocket API URL (live exchange).
pub const BINANCE_SPOT_SBE_WS_API_URL: &str =
    "wss://ws-api.binance.com:443/ws-api/v3?responseFormat=sbe&sbeSchemaId=3&sbeSchemaVersion=5";

/// Binance USD-M Futures WebSocket Trading API URL (live exchange).
pub const BINANCE_FUTURES_USD_WS_API_URL: &str = "wss://ws-fapi.binance.com/ws-fapi/v1";

/// Binance USD-M Futures WebSocket Trading API URL (testnet).
pub const BINANCE_FUTURES_USD_WS_API_TESTNET_URL: &str =
    "wss://testnet.binancefuture.com/ws-fapi/v1";

/// Binance Spot SBE WebSocket API URL (testnet).
pub const BINANCE_SPOT_SBE_WS_API_TESTNET_URL: &str = "wss://ws-api.testnet.binance.vision/ws-api/v3?responseFormat=sbe&sbeSchemaId=3&sbeSchemaVersion=5";

/// Binance Spot SBE WebSocket API URL (demo).
pub const BINANCE_SPOT_SBE_WS_API_DEMO_URL: &str =
    "wss://demo-ws-api.binance.com/ws-api/v3?responseFormat=sbe&sbeSchemaId=3&sbeSchemaVersion=5";

/// Binance Spot WebSocket base URL (testnet).
pub const BINANCE_SPOT_TESTNET_WS_URL: &str = "wss://stream.testnet.binance.vision/ws";

/// Binance Spot WebSocket base URL (demo).
pub const BINANCE_SPOT_DEMO_WS_URL: &str = "wss://demo-stream.binance.com/ws";

/// Binance USD-M Futures WebSocket base URL (demo).
pub const BINANCE_FUTURES_USD_DEMO_WS_URL: &str = "wss://demo-fstream.binance.com/ws";

/// Binance COIN-M Futures WebSocket base URL (demo).
pub const BINANCE_FUTURES_COIN_DEMO_WS_URL: &str = "wss://demo-dstream.binance.com/ws";

/// Binance USD-M Futures WebSocket base URL (testnet).
pub const BINANCE_FUTURES_USD_TESTNET_WS_URL: &str = "wss://fstream.binancefuture.com/ws";

/// Binance COIN-M Futures WebSocket base URL (testnet).
pub const BINANCE_FUTURES_COIN_TESTNET_WS_URL: &str = "wss://dstream.binancefuture.com/ws";

/// HTTP header name for the Binance API key.
pub const BINANCE_API_KEY_HEADER: &str = "X-MBX-APIKEY";

/// HTTP response header carrying the venue's minimum retry delay on HTTP 429 and 418 responses.
pub const BINANCE_RETRY_AFTER_HEADER: &str = "Retry-After";

/// Binance Spot API version path.
pub const BINANCE_SPOT_API_PATH: &str = "/api/v3";

/// Binance USD-M Futures API version path.
pub const BINANCE_FAPI_PATH: &str = "/fapi/v1";

/// Binance COIN-M Futures API version path.
pub const BINANCE_DAPI_PATH: &str = "/dapi/v1";

/// Binance European Options API version path.
pub const BINANCE_EAPI_PATH: &str = "/eapi/v1";

/// Binance SAPI version path for wallet, margin, and other account management endpoints.
pub const BINANCE_SAPI_PATH: &str = "/sapi/v1";

/// Binance Portfolio Margin API version path.
pub const BINANCE_PAPI_PATH: &str = "/papi/v1";

/// Describes a static rate limit quota for a product type.
#[derive(Clone, Copy, Debug)]
pub struct BinanceRateLimitQuota {
    /// Rate limit type.
    pub rate_limit_type: BinanceRateLimitType,
    /// Time interval unit.
    pub interval: BinanceRateLimitInterval,
    /// Number of intervals.
    pub interval_num: u32,
    /// Maximum allowed requests for the interval.
    pub limit: u32,
}

pub(crate) const BINANCE_SPOT_REQUEST_WEIGHT_PER_MINUTE: NonZeroU32 =
    NonZeroU32::new(6_000).expect("non-zero");

pub(crate) const BINANCE_SPOT_DEPTH_DEFAULT: u32 = 100;
pub(crate) const BINANCE_SPOT_DEPTH_MAX: u32 = 7500;
pub(crate) const BINANCE_US_SPOT_DEPTH_MAX: u32 = 5000;
pub(crate) const BINANCE_TRADE_LIMIT_MAX: u32 = 1000;
pub(crate) const BINANCE_SPOT_KLINE_LIMIT_MAX: u32 = 1000;
pub(crate) const BINANCE_FUTURES_KLINE_LIMIT_MAX: u32 = 1500;
pub(crate) const BINANCE_FUTURES_FUNDING_RATE_LIMIT_MAX: u32 = 1000;
pub(crate) const BINANCE_FUTURES_OPEN_INTEREST_HIST_LIMIT_MAX: u32 = 500;

/// Spot & margin REST limits (default IP weights).
///
/// References:
/// - <https://developers.binance.com/docs/binance-spot-api-docs/limits>
pub const BINANCE_SPOT_RATE_LIMITS: &[BinanceRateLimitQuota] = &[
    BinanceRateLimitQuota {
        rate_limit_type: BinanceRateLimitType::RequestWeight,
        interval: BinanceRateLimitInterval::Minute,
        interval_num: 1,
        limit: BINANCE_SPOT_REQUEST_WEIGHT_PER_MINUTE.get(),
    },
    BinanceRateLimitQuota {
        rate_limit_type: BinanceRateLimitType::Orders,
        interval: BinanceRateLimitInterval::Second,
        interval_num: 1,
        limit: 10,
    },
    BinanceRateLimitQuota {
        rate_limit_type: BinanceRateLimitType::Orders,
        interval: BinanceRateLimitInterval::Day,
        interval_num: 1,
        limit: 100_000,
    },
];

/// USD-M Futures REST limits (default IP weights).
///
/// References:
/// - <https://developers.binance.com/docs/derivatives/usds-margined-futures/general-info#limits>
pub const BINANCE_FAPI_RATE_LIMITS: &[BinanceRateLimitQuota] = &[
    BinanceRateLimitQuota {
        rate_limit_type: BinanceRateLimitType::RequestWeight,
        interval: BinanceRateLimitInterval::Minute,
        interval_num: 1,
        limit: 2_400,
    },
    BinanceRateLimitQuota {
        rate_limit_type: BinanceRateLimitType::Orders,
        interval: BinanceRateLimitInterval::Second,
        interval_num: 10,
        limit: 300,
    },
    BinanceRateLimitQuota {
        rate_limit_type: BinanceRateLimitType::Orders,
        interval: BinanceRateLimitInterval::Minute,
        interval_num: 1,
        limit: 1_200,
    },
];

/// COIN-M Futures REST limits (shared with USD-M Futures).
///
/// References:
/// - <https://developers.binance.com/docs/derivatives/coin-margined-futures/Important-CM-UM-Integration-Notice#a3-um-and-cm-share-the-same-rate-limit-pools>
pub const BINANCE_DAPI_RATE_LIMITS: &[BinanceRateLimitQuota] = &[
    BinanceRateLimitQuota {
        rate_limit_type: BinanceRateLimitType::RequestWeight,
        interval: BinanceRateLimitInterval::Minute,
        interval_num: 1,
        limit: 2_400,
    },
    BinanceRateLimitQuota {
        rate_limit_type: BinanceRateLimitType::Orders,
        interval: BinanceRateLimitInterval::Second,
        interval_num: 10,
        limit: 300,
    },
    BinanceRateLimitQuota {
        rate_limit_type: BinanceRateLimitType::Orders,
        interval: BinanceRateLimitInterval::Minute,
        interval_num: 1,
        limit: 1_200,
    },
];

/// Options REST limits (default IP weights).
///
/// References:
/// - <https://developers.binance.com/docs/derivatives/european-options/general-info#limits>
pub const BINANCE_EAPI_RATE_LIMITS: &[BinanceRateLimitQuota] = &[
    BinanceRateLimitQuota {
        rate_limit_type: BinanceRateLimitType::RequestWeight,
        interval: BinanceRateLimitInterval::Minute,
        interval_num: 1,
        limit: 3_000,
    },
    BinanceRateLimitQuota {
        rate_limit_type: BinanceRateLimitType::Orders,
        interval: BinanceRateLimitInterval::Second,
        interval_num: 1,
        limit: 5,
    },
    BinanceRateLimitQuota {
        rate_limit_type: BinanceRateLimitType::Orders,
        interval: BinanceRateLimitInterval::Minute,
        interval_num: 1,
        limit: 200,
    },
];

/// Portfolio Margin REST limits (default IP weights and account order counts).
///
/// References:
/// - <https://developers.binance.com/docs/derivatives/portfolio-margin/general-info>
pub const BINANCE_PAPI_RATE_LIMITS: &[BinanceRateLimitQuota] = &[
    BinanceRateLimitQuota {
        rate_limit_type: BinanceRateLimitType::RequestWeight,
        interval: BinanceRateLimitInterval::Minute,
        interval_num: 1,
        limit: 6_000,
    },
    BinanceRateLimitQuota {
        rate_limit_type: BinanceRateLimitType::Orders,
        interval: BinanceRateLimitInterval::Minute,
        interval_num: 1,
        limit: 1_200,
    },
];

/// WebSocket subscription rate limit: one message per 300 ms with no burst.
///
/// Binance limits incoming WebSocket messages (subscribe/unsubscribe) to 5 per second and
/// closes the connection with code 1008 ("Too many requests") when that is exceeded. A
/// `Quota::per_second(5)` token bucket allows a burst of 5 followed by one refill every
/// 200 ms, so up to 9 messages can land within the first rolling second and trip the
/// limit. A fixed 300 ms period (about 3.3 messages per second) spaces every message
/// evenly and stays under the venue limit with headroom.
pub static BINANCE_WS_SUBSCRIPTION_QUOTA: LazyLock<Quota> =
    LazyLock::new(|| Quota::with_period(Duration::from_millis(300)).expect("valid constant"));

/// WebSocket connection rate limit: 1 per second (conservative).
///
/// Binance limits connections to 300 per 5 minutes per IP. This conservative quota
/// of 1 per second helps avoid hitting the connection limit during reconnection storms.
pub static BINANCE_WS_CONNECTION_QUOTA: LazyLock<Quota> = LazyLock::new(|| {
    Quota::per_second(NonZeroU32::new(1).expect("non-zero")).expect("valid constant")
});

/// Pre-interned rate limit key for WebSocket subscription operations.
pub static BINANCE_RATE_LIMIT_KEY_SUBSCRIPTION: LazyLock<[Ustr; 1]> =
    LazyLock::new(|| [Ustr::from("subscription")]);

/// Binance error code for GTX (post-only) order rejection.
///
/// Returned when a GTX order would immediately match as taker.
pub const BINANCE_GTX_ORDER_REJECT_CODE: i64 = -5022;

/// Binance error code for new order rejected.
///
/// For spot `LIMIT_MAKER` orders, this code is returned with the message
/// "Order would immediately match and take." to indicate a post-only rejection.
pub const BINANCE_NEW_ORDER_REJECTED_CODE: i64 = -2010;

/// Binance error code returned when an order is not found.
pub const BINANCE_NO_SUCH_ORDER_CODE: i64 = -2013;

/// Binance error code returned when a listen key does not exist.
pub const BINANCE_INVALID_LISTEN_KEY_CODE: i64 = -1125;

/// Binance error code returned when order execution status is unknown.
pub const BINANCE_UNEXPECTED_RESPONSE_CODE: i64 = -1006;

/// Binance error code returned when order execution status is unknown.
pub const BINANCE_STATUS_UNKNOWN_CODE: i64 = -1007;

/// Binance USD-M Futures error code for `dualSidePosition` sync rejection between
/// UM (USDM) and CM (Coin-M) accounts on Portfolio Margin.
///
/// Returned when an order or position-mode change is incompatible with the
/// account-level hedge mode that PM keeps in sync across UM/CM.
pub const BINANCE_FUTURES_DUAL_SIDE_SYNC_REJECT_CODE: i64 = -4531;

/// Binance Spot `LIMIT_MAKER` rejection message.
///
/// This message is specific to post-only (`LIMIT_MAKER`) orders that would match immediately.
pub const BINANCE_SPOT_POST_ONLY_REJECT_MSG: &str = "Order would immediately match and take.";

/// Maximum depth of a Binance partial order book snapshot.
pub const BINANCE_PARTIAL_BOOK_DEPTH: usize = 20;

/// Valid order book depth levels for Binance.
pub const BINANCE_BOOK_DEPTHS: [u32; 7] = [5, 10, 20, 50, 100, 500, 1000];

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn test_venue_error_code_values() {
        assert_eq!(BINANCE_GTX_ORDER_REJECT_CODE, -5022);
        assert_eq!(BINANCE_NEW_ORDER_REJECTED_CODE, -2010);
        assert_eq!(BINANCE_NO_SUCH_ORDER_CODE, -2013);
        assert_eq!(BINANCE_INVALID_LISTEN_KEY_CODE, -1125);
        assert_eq!(BINANCE_UNEXPECTED_RESPONSE_CODE, -1006);
        assert_eq!(BINANCE_STATUS_UNKNOWN_CODE, -1007);
        assert_eq!(BINANCE_FUTURES_DUAL_SIDE_SYNC_REJECT_CODE, -4531);
    }

    #[rstest]
    #[case(BINANCE_SPOT_SBE_WS_API_URL)]
    #[case(BINANCE_SPOT_SBE_WS_API_TESTNET_URL)]
    #[case(BINANCE_SPOT_SBE_WS_API_DEMO_URL)]
    fn test_spot_sbe_ws_api_urls_use_current_schema(#[case] url: &str) {
        assert!(url.ends_with("sbeSchemaId=3&sbeSchemaVersion=5"));
    }

    #[rstest]
    fn test_ws_subscription_quota_paces_one_message_per_period() {
        let quota = *BINANCE_WS_SUBSCRIPTION_QUOTA;
        assert_eq!(quota.burst_size().get(), 1);
        assert_eq!(quota.replenish_interval(), Duration::from_millis(300));
    }
}
