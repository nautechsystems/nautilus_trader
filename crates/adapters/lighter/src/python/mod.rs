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

//! Python bindings from `pyo3`.
//!
//! Lighter's Python surface is intentionally narrow: configuration, environment
//! selection, and factories. Data and execution clients are consumed directly
//! through the Rust trait surface and are not exposed to Python.

#![expect(
    clippy::missing_errors_doc,
    reason = "errors documented on underlying Rust methods"
)]

pub mod config;
pub mod factories;

use std::time::{SystemTime, UNIX_EPOCH};

use nautilus_common::factories::{ClientConfig, DataClientFactory, ExecutionClientFactory};
use nautilus_core::{
    python::{to_pyruntime_err, to_pyvalue_err},
    register_pyo3_constants,
};
use nautilus_system::get_global_pyo3_registry;
use pyo3::prelude::*;

use crate::{
    common::{
        consts::{
            LIGHTER, LIGHTER_CLIENT_ID, LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX,
            LIGHTER_ROBINHOOD, LIGHTER_ROBINHOOD_CLIENT_ID, LIGHTER_ROBINHOOD_VENUE, LIGHTER_VENUE,
        },
        credential::Credential,
        enums::{LighterDeployment, LighterEnvironment, LighterPositionMarginMode},
        urls::lighter_chain_id,
    },
    config::{LighterBinaryOptionsConfig, LighterDataClientConfig, LighterExecutionClientConfig},
    factories::{LighterDataClientFactory, LighterExecutionClientFactory},
    http::{
        client::{LighterHttpClient, LighterRawHttpClient},
        models::LighterSendTxRequest,
        query::LighterEventKind,
    },
    signing::tx::{
        ApproveIntegratorTxInfo, LighterTx, TxContext, TxInfoJson, UpdateLeverageTxInfo,
    },
};

const TX_EXPIRY_MS: i64 = 5 * 60 * 1_000;

#[expect(clippy::needless_pass_by_value)]
fn extract_lighter_data_factory(
    py: Python<'_>,
    factory: Py<PyAny>,
) -> PyResult<Box<dyn DataClientFactory>> {
    match factory.extract::<LighterDataClientFactory>(py) {
        Ok(f) => Ok(Box::new(f)),
        Err(e) => Err(to_pyvalue_err(format!(
            "Failed to extract LighterDataClientFactory: {e}"
        ))),
    }
}

#[expect(clippy::needless_pass_by_value)]
fn extract_lighter_exec_factory(
    py: Python<'_>,
    factory: Py<PyAny>,
) -> PyResult<Box<dyn ExecutionClientFactory>> {
    match factory.extract::<LighterExecutionClientFactory>(py) {
        Ok(f) => Ok(Box::new(f)),
        Err(e) => Err(to_pyvalue_err(format!(
            "Failed to extract LighterExecutionClientFactory: {e}"
        ))),
    }
}

#[expect(clippy::needless_pass_by_value)]
fn extract_lighter_data_config(
    py: Python<'_>,
    config: Py<PyAny>,
) -> PyResult<Box<dyn ClientConfig>> {
    match config.extract::<LighterDataClientConfig>(py) {
        Ok(c) => Ok(Box::new(c)),
        Err(e) => Err(to_pyvalue_err(format!(
            "Failed to extract LighterDataClientConfig: {e}"
        ))),
    }
}

#[expect(clippy::needless_pass_by_value)]
fn extract_lighter_exec_config(
    py: Python<'_>,
    config: Py<PyAny>,
) -> PyResult<Box<dyn ClientConfig>> {
    match config.extract::<LighterExecutionClientConfig>(py) {
        Ok(c) => Ok(Box::new(c)),
        Err(e) => Err(to_pyvalue_err(format!(
            "Failed to extract LighterExecutionClientConfig: {e}"
        ))),
    }
}

async fn submit_integrator_revocation(environment: LighterEnvironment) -> anyhow::Result<String> {
    let credential = Credential::resolve(None, None, None, environment)?
        .ok_or_else(|| anyhow::anyhow!("no Lighter L2 credentials in env"))?;
    let chain_id = lighter_chain_id(environment);

    let raw = LighterRawHttpClient::new(environment, None, 30, None)?;
    let http = LighterHttpClient::from_raw(raw);
    http.verify_ecdsa_api_key(Some(&credential)).await?;
    let next_nonce = http
        .get_next_nonce(credential.account_index(), credential.api_key_index())
        .await?
        .nonce;

    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64;

    let tx = ApproveIntegratorTxInfo {
        context: TxContext {
            account_index: credential.account_index(),
            api_key_index: credential.api_key_index(),
            nonce: next_nonce,
            expired_at: now_ms.saturating_add(TX_EXPIRY_MS),
        },
        integrator_account_index: LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX as i64,
        max_perps_taker_fee: 0,
        max_perps_maker_fee: 0,
        max_spot_taker_fee: 0,
        max_spot_maker_fee: 0,
        approval_expiry: 0,
        skip_nonce: 0,
    };

    let signer = credential.tx_signer()?;
    let l2_signed = signer.sign(&tx, chain_id)?;
    let tx_info_str = TxInfoJson::approve_integrator(&tx, &l2_signed, "")?;
    let request = LighterSendTxRequest::new(tx.tx_type() as u8, tx_info_str);
    let response = http.send_tx(&request).await?;

    Ok(format!(
        "integrator={LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX} account_index={} tx_hash={}",
        credential.account_index(),
        response.tx_hash,
    ))
}

/// Revokes the Nautilus integrator approval when leaving the adapter on mainnet.
///
/// This cleanup call is not a trading-mode toggle. Mainnet trading through this
/// adapter requires the approval, and the next mainnet execution-client startup
/// records a fresh zero-fee approval. Testnet does not use integrator attribution
/// and requires no revocation.
///
/// See:
/// <https://nautilustrader.io/docs/nightly/integrations/lighter/#integrator-attribution>.
///
/// Reads mainnet L2 credentials from `LIGHTER_API_KEY_INDEX`, `LIGHTER_API_SECRET`,
/// and `LIGHTER_ACCOUNT_INDEX`.
///
/// Returns a status string on the awaitable; raises on failure.
#[pyo3_stub_gen::derive::gen_stub_pyfunction(module = "nautilus_trader.adapters.lighter")]
#[pyfunction]
#[pyo3(name = "revoke_lighter_integrator", signature = (environment = LighterEnvironment::Mainnet))]
fn py_revoke_lighter_integrator(
    py: Python<'_>,
    environment: LighterEnvironment,
) -> PyResult<Bound<'_, PyAny>> {
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        submit_integrator_revocation(environment)
            .await
            .map(|s| format!("submitted revocation for {s}"))
            .map_err(to_pyvalue_err)
    })
}

fn build_update_leverage_tx(
    account_index: i64,
    api_key_index: u8,
    nonce: i64,
    expired_at: i64,
    market_index: i64,
    initial_margin_fraction: u16,
    margin_mode: LighterPositionMarginMode,
) -> anyhow::Result<UpdateLeverageTxInfo> {
    anyhow::ensure!(
        (1..=10_000).contains(&initial_margin_fraction),
        "initial_margin_fraction must be in 1..=10_000, was {initial_margin_fraction}",
    );
    Ok(UpdateLeverageTxInfo {
        context: TxContext {
            account_index,
            api_key_index,
            nonce,
            expired_at,
        },
        market_index,
        initial_margin_fraction,
        margin_mode: margin_mode as u8,
        skip_nonce: 0,
    })
}

async fn submit_leverage_update(
    market_index: i64,
    initial_margin_fraction: u16,
    margin_mode: LighterPositionMarginMode,
    environment: LighterEnvironment,
    api_secret: Option<String>,
    account_index: Option<u64>,
    api_key_index: Option<u8>,
) -> anyhow::Result<String> {
    anyhow::ensure!(
        (1..=10_000).contains(&initial_margin_fraction),
        "initial_margin_fraction must be in 1..=10_000, was {initial_margin_fraction}",
    );
    let credential = Credential::resolve(api_secret, account_index, api_key_index, environment)?
        .ok_or_else(|| anyhow::anyhow!("no Lighter L2 credentials provided or in env"))?;
    let chain_id = lighter_chain_id(environment);

    let raw = LighterRawHttpClient::new(environment, None, 30, None)?;
    let http = LighterHttpClient::from_raw(raw);
    http.verify_ecdsa_api_key(Some(&credential)).await?;
    let next_nonce = http
        .get_next_nonce(credential.account_index(), credential.api_key_index())
        .await?
        .nonce;

    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64;
    let tx = build_update_leverage_tx(
        credential.account_index(),
        credential.api_key_index(),
        next_nonce,
        now_ms.saturating_add(TX_EXPIRY_MS),
        market_index,
        initial_margin_fraction,
        margin_mode,
    )?;

    let signer = credential.tx_signer()?;
    let l2_signed = signer.sign(&tx, chain_id)?;
    let tx_info_str = TxInfoJson::update_leverage(&tx, &l2_signed)?;
    let request = LighterSendTxRequest::new(tx.tx_type() as u8, tx_info_str);
    let response = http.send_tx(&request).await?;

    Ok(format!(
        "market_index={market_index} initial_margin_fraction={initial_margin_fraction} margin_mode={margin_mode:?} tx_hash={}",
        response.tx_hash,
    ))
}

/// Submits Lighter's native `UpdateLeverage` transaction (`tx_type = 20`) over HTTP.
///
/// Useful for Python bootstrap flows, such as switching isolated-only markets
/// (`market_margin_mode = 1`, which otherwise reject orders with `LIGHTER_21613`)
/// to `LighterPositionMarginMode.ISOLATED` before live order submission.
///
/// `initial_margin_fraction` is in venue ticks (1e-4 fraction): `2000` = 20% (5x),
/// `3333` = 33.33% (~3x), `1000` = 10% (10x). Valid range is `1..=10_000`.
///
/// Reads omitted L2 credentials from `LIGHTER_API_SECRET`, `LIGHTER_ACCOUNT_INDEX`,
/// and `LIGHTER_API_KEY_INDEX`.
#[pyo3_stub_gen::derive::gen_stub_pyfunction(module = "nautilus_trader.adapters.lighter")]
#[pyfunction]
#[pyo3(
    name = "update_lighter_leverage",
    signature = (
        market_index,
        initial_margin_fraction,
        margin_mode,
        environment = LighterEnvironment::Mainnet,
        api_secret = None,
        account_index = None,
        api_key_index = None,
    )
)]
fn py_update_lighter_leverage(
    py: Python<'_>,
    market_index: i64,
    initial_margin_fraction: u16,
    margin_mode: LighterPositionMarginMode,
    environment: LighterEnvironment,
    api_secret: Option<String>,
    account_index: Option<u64>,
    api_key_index: Option<u8>,
) -> PyResult<Bound<'_, PyAny>> {
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        submit_leverage_update(
            market_index,
            initial_margin_fraction,
            margin_mode,
            environment,
            api_secret,
            account_index,
            api_key_index,
        )
        .await
        .map_err(to_pyvalue_err)
    })
}

/// Exposed through `nautilus_trader.adapters.lighter`.
#[pymodule]
pub fn lighter(m: &Bound<'_, PyModule>) -> PyResult<()> {
    register_pyo3_constants!(
        "nautilus_trader.adapters.lighter",
        m,
        LIGHTER,
        LIGHTER_CLIENT_ID = *LIGHTER_CLIENT_ID,
        LIGHTER_VENUE = *LIGHTER_VENUE,
        LIGHTER_ROBINHOOD,
        LIGHTER_ROBINHOOD_CLIENT_ID = *LIGHTER_ROBINHOOD_CLIENT_ID,
        LIGHTER_ROBINHOOD_VENUE = *LIGHTER_ROBINHOOD_VENUE,
    );
    m.add_class::<LighterBinaryOptionsConfig>()?;
    m.add_class::<LighterDeployment>()?;
    m.add_class::<LighterEnvironment>()?;
    m.add_class::<LighterEventKind>()?;
    m.add_class::<LighterPositionMarginMode>()?;
    m.add_class::<LighterDataClientConfig>()?;
    m.add_class::<LighterDataClientFactory>()?;
    m.add_class::<LighterExecutionClientConfig>()?;
    m.add_class::<LighterExecutionClientFactory>()?;
    m.add_function(wrap_pyfunction!(py_revoke_lighter_integrator, m)?)?;
    m.add_function(wrap_pyfunction!(py_update_lighter_leverage, m)?)?;

    let registry = get_global_pyo3_registry();

    if let Err(e) =
        registry.register_factory_extractor(LIGHTER.to_string(), extract_lighter_data_factory)
    {
        return Err(to_pyruntime_err(format!(
            "Failed to register Lighter data factory extractor: {e}"
        )));
    }

    if let Err(e) =
        registry.register_exec_factory_extractor(LIGHTER.to_string(), extract_lighter_exec_factory)
    {
        return Err(to_pyruntime_err(format!(
            "Failed to register Lighter exec factory extractor: {e}"
        )));
    }

    if let Err(e) = registry.register_config_extractor(
        "LighterDataClientConfig".to_string(),
        extract_lighter_data_config,
    ) {
        return Err(to_pyruntime_err(format!(
            "Failed to register Lighter data config extractor: {e}"
        )));
    }

    if let Err(e) = registry.register_config_extractor(
        "LighterExecutionClientConfig".to_string(),
        extract_lighter_exec_config,
    ) {
        return Err(to_pyruntime_err(format!(
            "Failed to register Lighter exec config extractor: {e}"
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::cross(LighterPositionMarginMode::Cross, 0)]
    #[case::isolated(LighterPositionMarginMode::Isolated, 1)]
    fn test_build_update_leverage_tx_valid(
        #[case] mode: LighterPositionMarginMode,
        #[case] expected: u8,
    ) {
        let tx = build_update_leverage_tx(7, 5, 42, 1_000_000, 182, 2_000, mode).unwrap();
        assert_eq!(tx.context.account_index, 7);
        assert_eq!(tx.context.api_key_index, 5);
        assert_eq!(tx.context.nonce, 42);
        assert_eq!(tx.market_index, 182);
        assert_eq!(tx.initial_margin_fraction, 2_000);
        assert_eq!(tx.margin_mode, expected);
        assert_eq!(tx.skip_nonce, 0);
    }

    #[rstest]
    #[case::zero(0)]
    #[case::above_cap(10_001)]
    fn test_build_update_leverage_tx_rejects_out_of_range_imf(#[case] imf: u16) {
        let err = build_update_leverage_tx(
            7,
            5,
            42,
            1_000_000,
            182,
            imf,
            LighterPositionMarginMode::Isolated,
        )
        .unwrap_err();
        assert!(err.to_string().contains("1..=10_000"));
    }
}
