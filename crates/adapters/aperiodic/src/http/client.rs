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

//! HTTP transport for Binance USD-M instrument metadata.

use anyhow::Context;
use nautilus_common::live::dst::time::Instant;
use nautilus_core::time::wall_clock_now;
use nautilus_network::http::{HttpClient, HttpRedirectPolicy, RETRY_AFTER, parse_retry_after};
use parking_lot::Mutex;

use super::models::BinanceExchangeInfo;

const BINANCE_USDM_HTTP_ORIGIN: &str = "https://fapi.binance.com";
const EXCHANGE_INFO_PATH: &str = "/fapi/v1/exchangeInfo";
const HTTP_TIMEOUT_SECS: u64 = 10;

pub(crate) struct BinanceMetadataClient {
    client: HttpClient,
    exchange_info_url: String,
    cooldown_until: Mutex<Option<Instant>>,
}

impl BinanceMetadataClient {
    pub(crate) fn new(origin: Option<&str>) -> anyhow::Result<Self> {
        let origin = origin
            .unwrap_or(BINANCE_USDM_HTTP_ORIGIN)
            .trim_end_matches('/');
        let client = HttpClient::builder()
            .timeout_secs(HTTP_TIMEOUT_SECS)
            .redirect_policy(HttpRedirectPolicy::Reject)
            .redact_url(true)
            .header_keys(vec![RETRY_AFTER.to_string()])
            .build()?;

        Ok(Self {
            client,
            exchange_info_url: format!("{origin}{EXCHANGE_INFO_PATH}"),
            cooldown_until: Mutex::default(),
        })
    }

    pub(crate) async fn exchange_info(&self) -> anyhow::Result<BinanceExchangeInfo> {
        anyhow::ensure!(
            self.cooldown_until
                .lock()
                .is_none_or(|deadline| deadline <= Instant::now()),
            "Binance USD-M exchangeInfo is in a rate-limit cooldown",
        );

        let response = self
            .client
            .get(self.exchange_info_url.clone(), None, None, None, None)
            .await
            .context("Binance USD-M exchangeInfo request failed")?;

        if matches!(response.status.as_u16(), 418 | 429)
            && let Some(value) = response.headers.get(RETRY_AFTER.as_str())
            && let Ok(now) = wall_clock_now().try_into()
            && let Some(delay) = parse_retry_after(value, now)
            && let Some(deadline) = Instant::now().checked_add(delay)
        {
            let mut cooldown_until = self.cooldown_until.lock();
            *cooldown_until = (*cooldown_until).max(Some(deadline));
        }

        anyhow::ensure!(
            response.status.is_success(),
            "Binance USD-M exchangeInfo returned HTTP {}",
            response.status.as_str()
        );
        serde_json::from_slice(&response.body)
            .context("Invalid Binance USD-M exchangeInfo response")
    }
}
