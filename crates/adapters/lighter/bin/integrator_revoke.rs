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

//! Revoke the Nautilus integrator approval when leaving the adapter.
//!
//! This cleanup utility is not a trading-mode toggle. Live trading through this
//! adapter requires the approval; the next execution-client startup records a
//! fresh zero-fee approval.
//!
//! Submits a signed `ApproveIntegrator` tx with `approval_expiry = 0` and all
//! max fees `= 0`.
//!
//! See the Lighter integration guide:
//! <https://nautilustrader.io/docs/nightly/integrations/lighter/#integrator-attribution>.
//!
//! Environment selection: pass at most one argument, `mainnet` (default) or
//! `testnet`. Unknown and extra arguments are rejected.
//!
//! The command asks for confirmation before it contacts the venue. Only Enter on
//! an empty line confirms. A submitted revocation is not proof that the venue
//! executed it, so the output ends with the query for the transaction status.
//!
//! Environment variables:
//! - `LIGHTER_API_KEY_INDEX`, `LIGHTER_API_SECRET`, `LIGHTER_ACCOUNT_INDEX`
//!   (or `LIGHTER_TESTNET_*` variants) select the registered L2 trading credential.
//!
//! Run with:
//!
//! ```bash
//! cargo run -p nautilus-lighter --bin lighter-integrator-revoke           # mainnet
//! cargo run -p nautilus-lighter --bin lighter-integrator-revoke testnet   # testnet
//! ```

use std::{
    env,
    io::{BufRead, Write},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::Context;
use nautilus_lighter::{
    common::{
        consts::{LIGHTER_INTEGRATOR_APPROVAL_DOCS_URL, LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX},
        credential::Credential,
        enums::LighterEnvironment,
        urls::{lighter_chain_id, lighter_http_base_url},
    },
    http::{
        client::{LighterHttpClient, LighterRawHttpClient},
        models::LighterSendTxRequest,
    },
    signing::tx::{ApproveIntegratorTxInfo, LighterTx, TxContext, TxInfoJson},
};

const TX_EXPIRY_MS: i64 = 5 * 60 * 1_000;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    nautilus_common::logging::ensure_logging_initialized();

    let environment = parse_environment()?;
    let credential = Credential::resolve(None, None, None, environment)?
        .ok_or_else(|| anyhow::anyhow!("no Lighter L2 credentials in env"))?;
    let chain_id = lighter_chain_id(environment);

    println!();
    println!("Lighter integrator revocation");
    println!("  environment      : {environment:?}");
    println!("  chain_id         : {chain_id}");
    println!("  account_index    : {}", credential.account_index());
    println!("  api_key_index    : {}", credential.api_key_index());
    println!("  integrator       : {LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX}");
    println!("  approval_expiry  : 0  (revoke marker)");
    println!("  max fees         : 0  (revoke marker)");
    println!();
    println!("Use this cleanup utility only when leaving the Lighter adapter.");
    println!("Tagged orders will fail until approval is recorded again.");
    println!("Docs: {LIGHTER_INTEGRATOR_APPROVAL_DOCS_URL}");
    print!("\nProceed? [Enter to continue, any other input to abort] ");
    std::io::stdout().flush()?;
    confirm()?;

    let raw = LighterRawHttpClient::new(environment, None, 30, None)?;
    let http = LighterHttpClient::from_raw(raw);
    http.verify_ecdsa_api_key(Some(&credential)).await?;
    let next_nonce = http
        .get_next_nonce(credential.account_index(), credential.api_key_index())
        .await?
        .nonce;
    log::info!("Bootstrapped venue next_nonce={next_nonce}");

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
    log::info!(
        "Dispatching ApproveIntegrator revoke (tx_type={})",
        tx.tx_type() as u8
    );

    let response = http.send_tx(&request).await.with_context(|| {
        format!(
            "failed to submit transaction {} with nonce {next_nonce}",
            l2_signed.tx_hash_hex()
        )
    })?;

    println!();
    println!("Revocation submitted, which is not proof that the venue executed it.");
    println!(
        "To check, confirm that status is 2 (executed) and that event_info has no error in ae:"
    );
    println!(
        "  {}/api/v1/tx?by=hash&value={}",
        lighter_http_base_url(environment),
        response.tx_hash
    );
    Ok(())
}

fn parse_environment() -> anyhow::Result<LighterEnvironment> {
    const EXPECTED: &str = "expected at most one of 'mainnet' (default) or 'testnet'";

    let mut args = env::args_os().skip(1);
    let environment = match args.next() {
        None => LighterEnvironment::Mainnet,
        Some(value) if value == "mainnet" => LighterEnvironment::Mainnet,
        Some(value) if value == "testnet" => LighterEnvironment::Testnet,
        Some(value) => anyhow::bail!("Unknown environment '{}', {EXPECTED}", value.display()),
    };

    if let Some(value) = args.next() {
        anyhow::bail!("Unexpected argument '{}', {EXPECTED}", value.display());
    }

    Ok(environment)
}

fn confirm() -> anyhow::Result<()> {
    const REFUSED: &str = "Revocation not confirmed, nothing was sent to Lighter";

    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .context(REFUSED)?;
    anyhow::ensure!(matches!(line.as_str(), "\n" | "\r\n"), REFUSED);
    Ok(())
}
