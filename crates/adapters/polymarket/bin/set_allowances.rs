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

//! Sets Polygon CTF approvals, or V2 trading approvals with `--v2-pusd-max` or
//! `--v2-pusd-limit <amount>`.
//!
//! Run with `--help` for the cutover rule and wallet-specific approval options.
//!
//! # Usage
//!
//! ```sh
//! POLYMARKET_PK=0x... cargo run -p nautilus-polymarket --features allowances --bin polymarket-set-allowances
//! ```
//!
//! Set the maximum V2 pUSD allowance from an EOA:
//!
//! ```sh
//! cargo run -p nautilus-polymarket --features allowances --bin polymarket-set-allowances -- --v2-pusd-max
//! ```

use std::str::FromStr;

use alloy::{
    network::{EthereumWallet, ReceiptResponse},
    providers::ProviderBuilder,
    signers::local::PrivateKeySigner,
    transports::http::reqwest::{Client, redirect::Policy},
};
use alloy_primitives::{Address, U256};
use nautilus_core::consts::NAUTILUS_USER_AGENT;
use nautilus_polymarket::{
    common::credential::{EvmPrivateKey, RelayerApiKey},
    positions::{PolymarketPositionClient, PolymarketPositionOutcome, amounts::pusd_to_base_units},
    signing::eip712::{PolymarketApproval, approval_plan, approval_plan_v2},
};
use rust_decimal::Decimal;
use zeroize::Zeroizing;

const DEFAULT_POLYGON_RPC_URL: &str = "https://polygon.drpc.org";
const POLYGON_CHAIN_ID: u64 = 137;
const USAGE: &str = "\
Usage: polymarket-set-allowances [--v2-pusd-max | --v2-pusd-limit <amount>]

With no arguments, the command grants maximum pUSD and CTF operator approvals from the EOA.
For the separate CTF Neg Risk Adapter approvals, use Polymarket's wallet flow.
In EOA mode, both V2 flags grant ExchangeV3 operator approval on PositionManager for all V2 positions.

  --v2-pusd-max             Grant uncapped pUSD spending to ExchangeV3 from the funding EOA.
  --v2-pusd-limit <amount>  Cap ExchangeV3 pUSD spending at the specified amount. Starting with the
                            December 29, 2026 cutover (15:00 to 16:00 UTC), CLOB BUYs
                            require the uint256 maximum (2^256 - 1), even with ample
                            balance and a partial allowance covering the order and fees.
  -h, --help                Show this help.

The Relayer rejects bounded ExchangeV3 approvals from Deposit Wallets. For Deposit,
Proxy, and Safe Wallets, explicitly authorize trading approvals from the funder using
https://docs.polymarket.com/trading/wallets-auth#set-up-trading-approvals";

enum V2Allowance {
    Limited(Decimal),
    Maximum,
}

alloy::sol! {
    #[sol(rpc)]
    interface Erc20 {
        function approve(address spender, uint256 value) external returns (bool);
    }

    #[sol(rpc)]
    interface Erc1155 {
        function setApprovalForAll(address operator, bool approved) external;
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let allowance = match args.next().as_deref() {
        None => None,
        Some("-h" | "--help") if args.len() == 0 => {
            println!("{USAGE}");
            return Ok(());
        }
        Some("--v2-pusd-limit") => Some(V2Allowance::Limited(Decimal::from_str(
            &args.next().ok_or("Missing V2 pUSD limit")?,
        )?)),
        Some("--v2-pusd-max") => Some(V2Allowance::Maximum),
        Some(_) => return Err("Expected --v2-pusd-limit <amount> or --v2-pusd-max".into()),
    };

    if args.next().is_some() {
        return Err("Unexpected allowance argument".into());
    }

    dotenvy::dotenv().ok();

    let private_key = Zeroizing::new(
        std::env::var("POLYMARKET_PK").expect("POLYMARKET_PK environment variable must be set"),
    );

    let rpc_url =
        std::env::var("POLYGON_RPC_URL").unwrap_or_else(|_| DEFAULT_POLYGON_RPC_URL.to_string());

    let funder = std::env::var("POLYMARKET_FUNDER").ok();
    let deposit_wallet = if allowance.is_some() {
        match funder {
            Some(funder)
                if Address::from_str(&funder)?
                    != PrivateKeySigner::from_str(&private_key)?.address() =>
            {
                Some(funder)
            }
            _ => None,
        }
    } else {
        None
    };

    if let Some(funder) = deposit_wallet {
        let Some(V2Allowance::Limited(limit)) = allowance else {
            return Err(
                "Use Polymarket's wallet flow to grant maximum Deposit Wallet approvals".into(),
            );
        };

        let key = EvmPrivateKey::new(&private_key)?;
        let relayer_key = RelayerApiKey::resolve(None, None)?;
        let client =
            PolymarketPositionClient::new(&key, &funder, relayer_key, None, None, None, None)?
                .with_rpc_url(rpc_url);
        let outcome = client.approve_v2_trading(limit).await?.wait().await?;
        match outcome {
            PolymarketPositionOutcome::Confirmed { .. } => {
                println!("Confirmed Deposit Wallet V2 trading approvals");
            }
            _ => return Err("Deposit Wallet approvals were not confirmed".into()),
        }

        Ok(())
    } else {
        let amount = match allowance {
            Some(V2Allowance::Limited(limit)) => Some(pusd_to_base_units(limit)?),
            Some(V2Allowance::Maximum) => Some(U256::MAX),
            None => None,
        };

        run(&private_key, &rpc_url, amount).await
    }
}

async fn run(
    private_key: &str,
    rpc_url: &str,
    v2_pusd_allowance: Option<U256>,
) -> Result<(), Box<dyn std::error::Error>> {
    let private_key = EvmPrivateKey::new(private_key)?;
    let signer = PrivateKeySigner::from_str(private_key.as_hex())?;
    let wallet = EthereumWallet::from(signer);
    let client = Client::builder()
        .user_agent(NAUTILUS_USER_AGENT)
        .redirect(Policy::none())
        .build()?;
    let provider = ProviderBuilder::new()
        .with_chain_id(POLYGON_CHAIN_ID)
        .wallet(wallet)
        .connect_reqwest(client, rpc_url.parse()?);

    let approvals: Vec<_> = match v2_pusd_allowance {
        Some(amount) => approval_plan_v2(amount).into_iter().collect(),
        None => approval_plan().collect(),
    };

    for approval in approvals {
        match approval {
            PolymarketApproval::Collateral {
                contract,
                spender,
                amount,
            } => {
                let collateral = Erc20::new(contract, provider.clone());
                let call = collateral.approve(spender, amount);
                let receipt = call.send().await?.get_receipt().await?;
                receipt.ensure_success()?;
                println!(
                    "Approved pUSD collateral for {spender}: {}",
                    receipt.transaction_hash(),
                );
            }
            PolymarketApproval::ConditionalTokens {
                contract,
                operator,
                approved,
            } => {
                let ctf = Erc1155::new(contract, provider.clone());
                let call = ctf.setApprovalForAll(operator, approved);
                let receipt = call.send().await?.get_receipt().await?;
                receipt.ensure_success()?;
                println!(
                    "Approved position ledger {contract} for {operator}: {}",
                    receipt.transaction_hash(),
                );
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use axum::{
        Router,
        http::{HeaderMap, StatusCode},
    };

    use super::*;

    #[tokio::test]
    async fn test_allowance_requests_reject_redirects() {
        let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = origin.local_addr().unwrap();
        let destination = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = destination.local_addr().unwrap();
        let destination_requests = Arc::new(AtomicUsize::new(0));
        let requests = destination_requests.clone();
        let destination_router = Router::new().fallback(move || {
            let requests = requests.clone();
            async move {
                requests.fetch_add(1, Ordering::SeqCst);
                StatusCode::BAD_REQUEST
            }
        });

        let destination_task = tokio::spawn(async move {
            axum::serve(destination, destination_router).await.unwrap();
        });

        let origin_router = Router::new().fallback(move |headers: HeaderMap| async move {
            assert_eq!(headers["user-agent"], NAUTILUS_USER_AGENT);

            (
                StatusCode::TEMPORARY_REDIRECT,
                [("location", format!("http://{target}/rpc"))],
            )
        });

        let origin_task = tokio::spawn(async move {
            axum::serve(origin, origin_router).await.unwrap();
        });

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                &format!("http://{addr}/rpc"),
                None,
            ),
        )
        .await;
        origin_task.abort();
        destination_task.abort();

        assert_eq!(destination_requests.load(Ordering::SeqCst), 0);
        assert!(result.unwrap().unwrap_err().to_string().contains("307"));
    }
}
