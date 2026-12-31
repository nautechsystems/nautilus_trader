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

//! Instrument provider for loading and caching Coinbase instruments.

use std::sync::Arc;

use anyhow::Context;
use nautilus_core::{AtomicMap, UnixNanos};
use nautilus_model::{identifiers::InstrumentId, instruments::InstrumentAny};
use serde_json::Value;

use crate::{
    common::enums::CoinbaseProductType,
    http::{
        client::CoinbaseHttpClient,
        models::{Product, ProductsResponse},
        parse::{
            collect_response_rows, decode_response_rows, is_perpetual_product,
            is_supported_futures_asset, parse_instrument,
        },
    },
};

/// Loads and caches Coinbase instruments.
///
/// Wraps a [`CoinbaseHttpClient`] and provides methods for loading instruments
/// from the REST API or from pre-fetched JSON responses. Parsed instruments are
/// cached in the HTTP client's shared `AtomicMap`.
#[derive(Clone, Debug)]
pub struct CoinbaseInstrumentProvider {
    client: CoinbaseHttpClient,
}

impl CoinbaseInstrumentProvider {
    /// Creates a new [`CoinbaseInstrumentProvider`].
    #[must_use]
    pub fn new(client: CoinbaseHttpClient) -> Self {
        Self { client }
    }

    /// Returns a reference to the instrument cache.
    #[must_use]
    pub fn instruments(&self) -> &Arc<AtomicMap<InstrumentId, InstrumentAny>> {
        self.client.instruments()
    }

    /// Returns the number of cached instruments.
    #[must_use]
    pub fn count(&self) -> usize {
        self.client.instruments().len()
    }

    /// Returns a cached instrument by ID, if present.
    #[must_use]
    pub fn get(&self, instrument_id: &InstrumentId) -> Option<InstrumentAny> {
        self.client.instruments().get_cloned(instrument_id)
    }

    /// Loads all instruments from the Coinbase REST API and caches them.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or the response cannot be parsed.
    pub async fn load_all(&self) -> anyhow::Result<Vec<InstrumentAny>> {
        let (instruments, products) = self.fetch_instruments(None).await?;
        self.cache_instruments(&instruments, &products);
        Ok(instruments)
    }

    pub(crate) async fn fetch_instruments(
        &self,
        product_type: Option<CoinbaseProductType>,
    ) -> anyhow::Result<(Vec<InstrumentAny>, Vec<Product>)> {
        let ts_init = self.client.ts_now();
        let json = self.fetch_products().await?;
        Self::parse_products_response(&json, product_type, ts_init)
    }

    pub(crate) async fn fetch_instrument_definitions(
        &self,
    ) -> anyhow::Result<InstrumentDefinitions> {
        let ts_init = self.client.ts_now();
        let json = self.fetch_products().await?;
        let rows = decode_response_rows::<ProductsResponse, Product>(json, "products")
            .context("failed to decode products response")?;
        let (products, decode_error) = collect_response_rows(rows);
        let rows = Self::parse_products(&products, None, ts_init);
        let (instruments, parse_error) = collect_response_rows(rows);

        Ok(InstrumentDefinitions {
            instruments,
            products,
            error: decode_error.or(parse_error),
        })
    }

    /// Loads all instruments of a specific product type from the REST API.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or the response cannot be parsed.
    pub async fn load_all_filtered(
        &self,
        product_type: CoinbaseProductType,
    ) -> anyhow::Result<Vec<InstrumentAny>> {
        let (instruments, products) = self.fetch_instruments(Some(product_type)).await?;
        self.cache_instruments(&instruments, &products);
        Ok(instruments)
    }

    /// Loads and caches an instrument by product ID from the REST API.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The HTTP request fails.
    /// - The response cannot be parsed.
    /// - The returned product ID differs from the requested product ID.
    /// - The product is unsupported.
    pub async fn load(&self, product_id: &str) -> anyhow::Result<InstrumentAny> {
        let (instrument, product) = self.fetch_instrument(product_id).await?;
        self.cache_instruments(std::slice::from_ref(&instrument), &[product]);
        Ok(instrument)
    }

    pub(crate) async fn fetch_instrument(
        &self,
        product_id: &str,
    ) -> anyhow::Result<(InstrumentAny, Product)> {
        let ts_init = self.client.ts_now();
        let json = self
            .client
            .get_product(product_id)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to fetch product '{product_id}': {e}"))?;

        Self::parse_product_response(&json, ts_init, Some(product_id))
    }

    /// Parses a products list response and caches the instruments.
    ///
    /// Expects the JSON shape returned by `GET /products`: `{"products": [...]}`.
    ///
    /// # Errors
    ///
    /// Returns an error if the JSON cannot be deserialized or any product fails to parse.
    pub fn load_from_products_response(
        &self,
        json: &serde_json::Value,
    ) -> anyhow::Result<Vec<InstrumentAny>> {
        let (instruments, products) =
            Self::parse_products_response(json, None, self.client.ts_now())?;
        self.cache_instruments(&instruments, &products);
        Ok(instruments)
    }

    /// Parses a products list response, filtering by product type, and caches the instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the JSON cannot be deserialized or any product fails to parse.
    pub fn load_from_products_response_filtered(
        &self,
        json: &serde_json::Value,
        product_type: CoinbaseProductType,
    ) -> anyhow::Result<Vec<InstrumentAny>> {
        let (instruments, products) =
            Self::parse_products_response(json, Some(product_type), self.client.ts_now())?;
        self.cache_instruments(&instruments, &products);
        Ok(instruments)
    }

    /// Parses a single product response and caches the instrument.
    ///
    /// Expects the JSON shape returned by `GET /products/{product_id}`.
    ///
    /// # Errors
    ///
    /// Returns an error if the JSON cannot be deserialized or the product fails to parse.
    pub fn load_from_product_response(
        &self,
        json: &serde_json::Value,
    ) -> anyhow::Result<InstrumentAny> {
        let (instrument, product) = Self::parse_product_response(json, self.client.ts_now(), None)?;
        self.cache_instruments(std::slice::from_ref(&instrument), &[product]);
        Ok(instrument)
    }

    fn cache_instruments(&self, instruments: &[InstrumentAny], products: &[Product]) {
        self.client.cache_instruments(instruments);
        self.client.record_product_aliases(products);
    }

    async fn fetch_products(&self) -> anyhow::Result<Value> {
        self.client
            .get_products()
            .await
            .context("failed to fetch products")
    }

    fn parse_products_response(
        json: &serde_json::Value,
        product_type: Option<CoinbaseProductType>,
        ts_init: UnixNanos,
    ) -> anyhow::Result<(Vec<InstrumentAny>, Vec<Product>)> {
        let response: ProductsResponse =
            serde_json::from_value(json.clone()).map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut instruments = Vec::with_capacity(response.products.len());

        for instrument in Self::parse_products(&response.products, product_type, ts_init) {
            let instrument = instrument?;
            instruments.push(instrument);
        }

        Ok((instruments, response.products))
    }

    fn parse_products(
        products: &[Product],
        product_type: Option<CoinbaseProductType>,
        ts_init: UnixNanos,
    ) -> impl Iterator<Item = anyhow::Result<InstrumentAny>> + '_ {
        products.iter().filter_map(move |product| {
            if product_type.is_some_and(|kind| product.product_type != kind) {
                return None;
            }

            if !is_supported_product(product) {
                log::debug!("Skipping unsupported product '{}'", product.product_id);
                return None;
            }

            let result = parse_instrument(product, ts_init)
                .with_context(|| format!("failed to parse product '{}'", product.product_id));
            Some(result)
        })
    }

    fn parse_product_response(
        json: &serde_json::Value,
        ts_init: UnixNanos,
        expected_product_id: Option<&str>,
    ) -> anyhow::Result<(InstrumentAny, Product)> {
        let product: Product =
            serde_json::from_value(json.clone()).map_err(|e| anyhow::anyhow!("{e}"))?;

        if let Some(expected) = expected_product_id {
            anyhow::ensure!(
                product.product_id.as_str() == expected,
                "expected product '{expected}', received '{}'",
                product.product_id,
            );
        }

        anyhow::ensure!(
            is_supported_product(&product),
            "Unsupported product '{}' (type={}, non_crypto={})",
            product.product_id,
            product.product_type,
            product
                .future_product_details
                .as_ref()
                .is_some_and(|d| d.non_crypto),
        );

        let instrument = parse_instrument(&product, ts_init)?;
        Ok((instrument, product))
    }
}

pub(crate) struct InstrumentDefinitions {
    pub(crate) instruments: Vec<InstrumentAny>,
    pub(crate) products: Vec<Product>,
    pub(crate) error: Option<anyhow::Error>,
}

/// Returns whether a product is supported for instrument parsing.
///
/// Rejects unknown product types and non-crypto futures (energy, metals, stocks).
fn is_supported_product(product: &Product) -> bool {
    match product.product_type {
        CoinbaseProductType::Unknown => false,
        CoinbaseProductType::Future => {
            match &product.future_product_details {
                Some(details) => is_supported_futures_asset(details),
                // Dated futures need contract_expiry from details; perpetuals
                // can still be parsed via the display_name heuristic
                None => is_perpetual_product(product),
            }
        }
        CoinbaseProductType::Spot => true,
    }
}

#[cfg(test)]
mod tests {
    use nautilus_model::{instruments::Instrument, types::Quantity};
    use rstest::rstest;
    use serde_json::json;

    use super::*;
    use crate::common::testing::load_test_fixture;

    fn provider() -> CoinbaseInstrumentProvider {
        CoinbaseInstrumentProvider::new(CoinbaseHttpClient::default())
    }

    #[rstest]
    fn test_provider_starts_empty() {
        let provider = provider();
        assert_eq!(provider.count(), 0);
    }

    #[rstest]
    fn test_load_single_spot_product() {
        let provider = provider();
        let json_str = load_test_fixture("http_product.json");
        let json: serde_json::Value = serde_json::from_str(&json_str).unwrap();

        let instrument = provider.load_from_product_response(&json).unwrap();

        assert!(matches!(instrument, InstrumentAny::CurrencyPair(_)));
        assert_eq!(instrument.id().symbol.as_str(), "BTC-USD");
        assert_eq!(instrument.id().venue.as_str(), "COINBASE");
        assert_eq!(provider.count(), 1);
        assert!(provider.get(&instrument.id()).is_some());
    }

    #[rstest]
    #[case::older_response(10, true)]
    #[case::response_only(30, false)]
    fn test_product_response_preserves_live_definition(
        #[case] timestamp: u64,
        #[case] cache: bool,
    ) {
        let provider = provider();
        let mut response: serde_json::Value =
            serde_json::from_str(&load_test_fixture("http_product.json")).unwrap();
        response["price_increment"] = serde_json::json!("0.01");
        let (latest, product) = CoinbaseInstrumentProvider::parse_product_response(
            &response,
            UnixNanos::from(20),
            None,
        )
        .unwrap();
        provider.cache_instruments(std::slice::from_ref(&latest), &[product]);

        response["price_increment"] = serde_json::json!("0.001");
        let (fetched, product) = CoinbaseInstrumentProvider::parse_product_response(
            &response,
            UnixNanos::from(timestamp),
            None,
        )
        .unwrap();

        if cache {
            provider.cache_instruments(std::slice::from_ref(&fetched), &[product]);
        }

        let cached = provider.get(&latest.id()).unwrap();
        assert_eq!(fetched.ts_init(), UnixNanos::from(timestamp));
        assert_eq!(fetched.price_increment().to_string(), "0.001");
        assert_eq!(cached.ts_init(), UnixNanos::from(20));
        assert_eq!(cached.price_increment().to_string(), "0.01");
    }

    #[rstest]
    fn test_load_spot_products_from_list() {
        let provider = provider();
        let json_str = load_test_fixture("http_products.json");
        let json: serde_json::Value = serde_json::from_str(&json_str).unwrap();

        let instruments = provider.load_from_products_response(&json).unwrap();

        assert_eq!(instruments.len(), 2);
        assert_eq!(provider.count(), 2);

        for inst in &instruments {
            assert!(matches!(inst, InstrumentAny::CurrencyPair(_)));
            assert!(provider.get(&inst.id()).is_some());
        }
    }

    #[rstest]
    fn test_load_future_products_distinguishes_perp_and_dated() {
        let provider = provider();
        let json_str = load_test_fixture("http_products_future.json");
        let json: serde_json::Value = serde_json::from_str(&json_str).unwrap();

        let instruments = provider.load_from_products_response(&json).unwrap();

        assert_eq!(instruments.len(), 2);
        assert_eq!(provider.count(), 2);

        assert!(
            matches!(&instruments[0], InstrumentAny::CryptoPerpetual(_)),
            "Expected CryptoPerpetual, was {:?}",
            instruments[0]
        );
        assert!(
            matches!(&instruments[1], InstrumentAny::CryptoFuture(_)),
            "Expected CryptoFuture, was {:?}",
            instruments[1]
        );
    }

    #[rstest]
    fn test_load_filtered_spot_only() {
        let provider = provider();
        let json_str = load_test_fixture("http_products.json");
        let json: serde_json::Value = serde_json::from_str(&json_str).unwrap();

        let instruments = provider
            .load_from_products_response_filtered(&json, CoinbaseProductType::Spot)
            .unwrap();

        assert_eq!(instruments.len(), 2);
        for inst in &instruments {
            assert!(matches!(inst, InstrumentAny::CurrencyPair(_)));
        }
    }

    #[rstest]
    fn test_load_filtered_future_excludes_spot() {
        let provider = provider();
        let json_str = load_test_fixture("http_products.json");
        let json: serde_json::Value = serde_json::from_str(&json_str).unwrap();

        let instruments = provider
            .load_from_products_response_filtered(&json, CoinbaseProductType::Future)
            .unwrap();

        assert_eq!(instruments.len(), 0);
        assert_eq!(provider.count(), 0);
    }

    #[rstest]
    fn test_cache_updates_on_reload() {
        let provider = provider();
        let json_str = load_test_fixture("http_product.json");
        let json: serde_json::Value = serde_json::from_str(&json_str).unwrap();

        let first = provider.load_from_product_response(&json).unwrap();
        assert_eq!(provider.count(), 1);

        let second = provider.load_from_product_response(&json).unwrap();
        assert_eq!(provider.count(), 1);
        assert_eq!(first.id(), second.id());
    }

    #[rstest]
    fn test_cache_accumulates_across_loads() {
        let provider = provider();

        let spot_json_str = load_test_fixture("http_products.json");
        let spot_json: serde_json::Value = serde_json::from_str(&spot_json_str).unwrap();
        provider.load_from_products_response(&spot_json).unwrap();
        assert_eq!(provider.count(), 2);

        let future_json_str = load_test_fixture("http_products_future.json");
        let future_json: serde_json::Value = serde_json::from_str(&future_json_str).unwrap();
        provider.load_from_products_response(&future_json).unwrap();
        assert_eq!(provider.count(), 4);
    }

    #[rstest]
    fn test_get_returns_none_for_missing_instrument() {
        let provider = provider();
        let missing_id = InstrumentId::from("MISSING-PAIR.COINBASE");
        assert!(provider.get(&missing_id).is_none());
    }

    #[rstest]
    fn test_load_from_invalid_json_returns_error() {
        let provider = provider();
        let invalid = json!({"not_a_product": true});
        assert!(provider.load_from_product_response(&invalid).is_err());
    }

    #[rstest]
    fn test_load_from_invalid_products_response_returns_error() {
        let provider = provider();
        let invalid = json!({"not_products": []});
        assert!(provider.load_from_products_response(&invalid).is_err());
    }

    #[rstest]
    fn test_load_from_products_response_preserves_cache_on_conversion_failure() {
        let provider = provider();
        let fixture = load_test_fixture("http_products.json");
        let mut response: Value = serde_json::from_str(&fixture).unwrap();
        response["products"][1]["price_increment"] = json!("invalid");

        let failure = provider.load_from_products_response(&response).unwrap_err();

        assert!(format!("{failure:#}").contains("Failed to parse price 'invalid'"));
        assert_eq!(provider.count(), 0);
    }

    #[rstest]
    fn test_spot_instrument_precision() {
        let provider = provider();
        let json_str = load_test_fixture("http_product.json");
        let json: serde_json::Value = serde_json::from_str(&json_str).unwrap();

        let instrument = provider.load_from_product_response(&json).unwrap();

        assert_eq!(instrument.price_precision(), 2);
        assert_eq!(instrument.size_precision(), 8);
    }

    #[rstest]
    fn test_perpetual_instrument_fields() {
        let provider = provider();
        let json_str = load_test_fixture("http_products_future.json");
        let json: serde_json::Value = serde_json::from_str(&json_str).unwrap();

        let instruments = provider.load_from_products_response(&json).unwrap();
        let perp = match &instruments[0] {
            InstrumentAny::CryptoPerpetual(p) => p,
            other => panic!("Expected CryptoPerpetual, was {other:?}"),
        };

        assert_eq!(perp.base_currency().unwrap().code, "BTC");
        assert_eq!(perp.quote_currency().code, "USD");
        assert_eq!(perp.multiplier, Quantity::from("0.01"));
    }

    #[rstest]
    fn test_future_instrument_has_expiry() {
        let provider = provider();
        let json_str = load_test_fixture("http_products_future.json");
        let json: serde_json::Value = serde_json::from_str(&json_str).unwrap();

        let instruments = provider.load_from_products_response(&json).unwrap();
        let future = match &instruments[1] {
            InstrumentAny::CryptoFuture(f) => f,
            other => panic!("Expected CryptoFuture, was {other:?}"),
        };

        // 2026-04-24T15:00:00Z
        assert_eq!(future.expiration_ns.as_u64(), 1_777_042_800_000_000_000);
        assert_eq!(future.base_currency().unwrap().code, "BTC");
    }

    /// Loads the spot fixture JSON and patches `product_type` and
    /// `future_product_details` to build a Product with controlled support fields.
    fn make_product(product_type: &str, future_details: Option<serde_json::Value>) -> Product {
        let json_str = load_test_fixture("http_product.json");
        let mut json: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        json["product_type"] = serde_json::Value::String(product_type.to_string());

        if let Some(details) = future_details {
            json["future_product_details"] = details;
        } else {
            json["future_product_details"] = serde_json::Value::Null;
        }

        serde_json::from_value(json).unwrap()
    }

    #[rstest]
    #[case::spot("SPOT", None, true)]
    #[case::future_crypto(
        "FUTURE",
        Some(json!({"venue":"cde","contract_code":"BIT","contract_expiry":"2026-04-24T15:00:00Z","contract_size":"0.01","contract_root_unit":"BTC","group_description":"","contract_expiry_timezone":"","group_short_description":"","risk_managed_by":"MANAGED_BY_FCM","contract_expiry_type":"EXPIRING","contract_display_name":"","non_crypto":false,"futures_asset_type":"FUTURES_ASSET_TYPE_CRYPTO"})),
        true
    )]
    #[case::future_no_details("FUTURE", None, false)]
    #[case::future_no_asset_type(
        "FUTURE",
        Some(json!({"venue":"cde","contract_code":"BIT","contract_expiry":"2026-04-24T15:00:00Z","contract_size":"0.01","contract_root_unit":"BTC","group_description":"","contract_expiry_timezone":"","group_short_description":"","risk_managed_by":"MANAGED_BY_FCM","contract_expiry_type":"EXPIRING","contract_display_name":"","non_crypto":false})),
        true
    )]
    #[case::unknown("UNKNOWN_PRODUCT_TYPE", None, false)]
    #[case::future_non_crypto(
        "FUTURE",
        Some(json!({"venue":"cde","contract_code":"BIT","contract_expiry":"2026-04-24T15:00:00Z","contract_size":"0.01","contract_root_unit":"BTC","group_description":"","contract_expiry_timezone":"","group_short_description":"","risk_managed_by":"MANAGED_BY_FCM","contract_expiry_type":"EXPIRING","contract_display_name":"","non_crypto":true,"futures_asset_type":"FUTURES_ASSET_TYPE_CRYPTO"})),
        false
    )]
    #[case::future_energy(
        "FUTURE",
        Some(json!({"venue":"cde","contract_code":"OIL","contract_expiry":"2026-04-24T15:00:00Z","contract_size":"1","contract_root_unit":"OIL","group_description":"","contract_expiry_timezone":"","group_short_description":"","risk_managed_by":"MANAGED_BY_FCM","contract_expiry_type":"EXPIRING","contract_display_name":"","non_crypto":false,"futures_asset_type":"FUTURES_ASSET_TYPE_ENERGY"})),
        false
    )]
    #[case::future_metals(
        "FUTURE",
        Some(json!({"venue":"cde","contract_code":"GLD","contract_expiry":"2026-04-24T15:00:00Z","contract_size":"1","contract_root_unit":"GLD","group_description":"","contract_expiry_timezone":"","group_short_description":"","risk_managed_by":"MANAGED_BY_FCM","contract_expiry_type":"EXPIRING","contract_display_name":"","non_crypto":false,"futures_asset_type":"FUTURES_ASSET_TYPE_METALS"})),
        false
    )]
    #[case::future_stocks(
        "FUTURE",
        Some(json!({"venue":"cde","contract_code":"SPX","contract_expiry":"2026-04-24T15:00:00Z","contract_size":"1","contract_root_unit":"SPX","group_description":"","contract_expiry_timezone":"","group_short_description":"","risk_managed_by":"MANAGED_BY_FCM","contract_expiry_type":"EXPIRING","contract_display_name":"","non_crypto":false,"futures_asset_type":"FUTURES_ASSET_TYPE_STOCKS"})),
        false
    )]
    fn test_is_supported_product(
        #[case] product_type: &str,
        #[case] future_details: Option<serde_json::Value>,
        #[case] expected: bool,
    ) {
        let product = make_product(product_type, future_details);
        assert_eq!(is_supported_product(&product), expected);
    }

    #[rstest]
    fn test_load_from_product_response_rejects_unsupported() {
        let provider = provider();
        let json_str = load_test_fixture("http_product.json");
        let mut json: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        json["product_type"] = serde_json::Value::String("OPTIONS".to_string());

        let result = provider.load_from_product_response(&json);

        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("Unsupported product"),
            "Expected 'Unsupported product' in error, was: {err_msg}"
        );
    }

    #[rstest]
    fn test_future_no_details_with_perp_display_name_is_supported() {
        let json_str = load_test_fixture("http_product.json");
        let mut json: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        json["product_type"] = serde_json::Value::String("FUTURE".to_string());
        json["display_name"] = serde_json::Value::String("BTC PERP".to_string());
        json["future_product_details"] = serde_json::Value::Null;

        let product: Product = serde_json::from_value(json).unwrap();

        assert!(is_supported_product(&product));
    }

    #[rstest]
    fn test_future_no_details_without_perp_display_name_is_unsupported() {
        let product = make_product("FUTURE", None);
        assert!(!is_supported_product(&product));
    }

    #[rstest]
    fn test_bulk_load_skips_unsupported_products() {
        let provider = provider();
        let spot_json_str = load_test_fixture("http_product.json");
        let spot_json: serde_json::Value = serde_json::from_str(&spot_json_str).unwrap();

        let mut unknown_json = spot_json.clone();
        unknown_json["product_id"] = serde_json::Value::String("UNKNOWN-PAIR".to_string());
        unknown_json["product_type"] = serde_json::Value::String("OPTIONS".to_string());

        let response = json!({
            "products": [spot_json, unknown_json],
            "num_products": 2
        });

        let instruments = provider.load_from_products_response(&response).unwrap();

        assert_eq!(instruments.len(), 1);
        assert_eq!(instruments[0].id().symbol.as_str(), "BTC-USD");
        assert_eq!(provider.count(), 1);
    }

    #[rstest]
    fn test_bulk_load_with_unknown_product_metadata() {
        let provider = provider();
        let fixture = load_test_fixture("http_products_future.json");
        let mut response: serde_json::Value = serde_json::from_str(&fixture).unwrap();
        let products = response["products"].as_array_mut().unwrap();
        products[0]["product_venue"] = json!("NEW_VENUE");
        let mut unknown_asset = products[1].clone();
        unknown_asset["product_id"] = json!("NEW-ASSET-CDE");
        unknown_asset["future_product_details"]["futures_asset_type"] =
            json!("FUTURES_ASSET_TYPE_INDICES");
        products.push(unknown_asset);
        response["num_products"] = json!(3);

        let instruments = provider.load_from_products_response(&response).unwrap();

        assert_eq!(instruments.len(), 2);
        assert_eq!(instruments[0].raw_symbol().as_str(), "BIP-20DEC30-CDE");
        assert!(matches!(instruments[0], InstrumentAny::CryptoPerpetual(_)));
        assert_eq!(instruments[1].raw_symbol().as_str(), "BIT-24APR26-CDE");
        assert!(matches!(instruments[1], InstrumentAny::CryptoFuture(_)));
        assert_eq!(provider.count(), 2);
    }
}
