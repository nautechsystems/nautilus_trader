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

//! Phase 0 venue-research probe for Derive ERC-20 spot.
//!
//! Submits a far-from-spread limit BUY on `ETH-USDC` signed via the Trade
//! module, captures the venue response, cancels, then repeats with
//! `reduce_only=true` to test the venue's spot reduce-only semantics.
//!
//! Run with `cargo run -p nautilus-derive --bin derive-spot-research --features examples`.
//!
//! Credentials come from the standard Derive env vars resolved by
//! [`DeriveCredential::resolve`] (`DERIVE_*` on mainnet, `DERIVE_TESTNET_*` on
//! testnet).

use std::{
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};

use alloy::{
    primitives::{Address, B256, U256},
    signers::local::PrivateKeySigner,
};
use nautilus_derive::{
    common::{
        consts::{
            ACTION_TYPEHASH, DERIVE_NAUTILUS_REFERRAL_CODE, domain_separator_for,
            trade_module_address_for,
        },
        credential::DeriveCredential,
        enums::{
            DeriveEnvironment, DeriveInstrumentType, DeriveOrderSide, DeriveOrderStatus,
            DeriveOrderType, DeriveTimeInForce,
        },
        urls::rest_url,
    },
    http::{
        client::{DeriveCredentials, DeriveHttpClient},
        models::{DeriveInstrument, DeriveOrder},
        query::{
            DeriveCancelAllParams, DeriveCancelParams, DeriveOrderParams, DeriveSignedEnvelope,
        },
    },
    signing::{
        eip712::{ActionContext, SignedAction},
        encoding::{parse_address_const, parse_b256_const},
        modules::trade::TradeModuleData,
        nonce::NonceManager,
    },
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::Serialize;
use serde_json::json;

const SIGNATURE_EXPIRY_SECS: i64 = 600;
const POST_SUBMIT_DELAY: Duration = Duration::from_secs(2);

struct ProbeSession {
    client: DeriveHttpClient,
    subaccount_id: u64,
    wallet_address: String,
    owner: Address,
    signer: PrivateKeySigner,
    module_address: Address,
    domain_separator: B256,
    action_typehash: B256,
    out_dir: PathBuf,
}

struct ProbeOrderSpec<'a> {
    limit_price: Decimal,
    amount: Decimal,
    side: DeriveOrderSide,
    reduce_only: bool,
    tif: DeriveTimeInForce,
    label: &'a str,
}

impl ProbeSession {
    fn from_env(environment: DeriveEnvironment, out_dir: PathBuf) -> anyhow::Result<Self> {
        let credential = DeriveCredential::resolve(None, None, None, environment)?;
        log::warn!(
            "Spot research probe: environment={environment:?} subaccount={} wallet={}",
            credential.subaccount_id(),
            credential.wallet_address(),
        );

        let credentials = DeriveCredentials::new(
            credential.wallet_address().to_owned(),
            credential.session_key(),
        )
        .map_err(|e| anyhow::anyhow!("failed to build credentials: {e}"))?;
        let signer = credentials.signer.clone();
        let client = DeriveHttpClient::with_credentials(
            rest_url(environment),
            credentials,
            None,
            None,
            None,
        )
        .map_err(|e| anyhow::anyhow!("failed to build http client: {e}"))?;
        let owner: Address = credential
            .wallet_address()
            .parse()
            .map_err(|e| anyhow::anyhow!("failed to parse wallet_address: {e}"))?;
        let module_address = parse_address_const(
            trade_module_address_for(environment),
            "trade_module_address",
        )?;
        let domain_separator =
            parse_b256_const(domain_separator_for(environment), "domain_separator")?;
        let action_typehash = parse_b256_const(ACTION_TYPEHASH, "ACTION_TYPEHASH")?;

        Ok(Self {
            client,
            subaccount_id: credential.subaccount_id(),
            wallet_address: credential.wallet_address().to_owned(),
            owner,
            signer,
            module_address,
            domain_separator,
            action_typehash,
            out_dir,
        })
    }

    async fn submit_signed_order(
        &self,
        instrument: &DeriveInstrument,
        spec: &ProbeOrderSpec<'_>,
    ) -> anyhow::Result<DeriveOrder> {
        let asset_address: Address = instrument
            .base_asset_address
            .parse()
            .map_err(|e| anyhow::anyhow!("parse base_asset_address: {e}"))?;
        let sub_id = U256::from_str_radix(instrument.base_asset_sub_id.as_str(), 10)
            .map_err(|e| anyhow::anyhow!("parse base_asset_sub_id as U256: {e}"))?;
        let max_fee = dec!(1000);

        let trade = TradeModuleData {
            asset_address,
            sub_id,
            limit_price: spec.limit_price,
            amount: spec.amount,
            max_fee,
            recipient_id: self.subaccount_id,
            is_bid: matches!(spec.side, DeriveOrderSide::Buy),
        };

        let nonce = NonceManager
            .next_nonce(&self.wallet_address, self.subaccount_id)
            .map_err(|e| anyhow::anyhow!("nonce allocation: {e}"))?;
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs() as i64;

        let ctx = ActionContext {
            subaccount_id: self.subaccount_id,
            nonce,
            module_address: self.module_address,
            signature_expiry_sec: now_secs + SIGNATURE_EXPIRY_SECS,
            owner: self.owner,
            signer: self.signer.address(),
        };

        let mut action =
            SignedAction::new(ctx, &trade, self.domain_separator, self.action_typehash);
        action
            .sign(&self.signer)
            .map_err(|e| anyhow::anyhow!("sign trade: {e}"))?;

        let payload = DeriveOrderParams {
            envelope: DeriveSignedEnvelope::from_signed_action(&action),
            instrument_name: instrument.instrument_name,
            direction: spec.side,
            order_type: DeriveOrderType::Limit,
            time_in_force: spec.tif,
            limit_price: spec.limit_price,
            amount: spec.amount,
            max_fee,
            label: spec.label.to_string(),
            referral_code: DERIVE_NAUTILUS_REFERRAL_CODE.to_string(),
            reduce_only: spec.reduce_only.then_some(true),
            mmp: None,
            trigger_price: None,
            trigger_price_type: None,
            trigger_type: None,
        };

        fs::write(
            self.out_dir.join(format!("{}_request.json", spec.label)),
            serde_json::to_vec_pretty(&payload)?,
        )?;

        log::info!(
            "submitting probe order instrument={} label={} price={} amount={} side={:?} reduce_only={}",
            instrument.instrument_name,
            spec.label,
            spec.limit_price,
            spec.amount,
            spec.side,
            spec.reduce_only,
        );
        self.client
            .submit_order(&payload)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    async fn cancel_order_outcome(&self, instrument_name: &str, order_id: &str, out_label: &str) {
        log::info!("{out_label}: cancelling order_id={order_id}");
        let cancel = self
            .client
            .cancel_order(&DeriveCancelParams::new(
                self.subaccount_id,
                instrument_name,
                order_id,
            ))
            .await
            .map(|_| json!({}))
            .map_err(|e| anyhow::anyhow!("{e}"));
        write_outcome(&self.out_dir, out_label, &cancel);
    }

    async fn cancel_if_open(
        &self,
        instrument_name: &str,
        submit_outcome: &anyhow::Result<DeriveOrder>,
        out_label: &str,
    ) {
        if let Ok(order) = submit_outcome
            && order.order_status == DeriveOrderStatus::Open
        {
            self.cancel_order_outcome(instrument_name, &order.order_id, out_label)
                .await;
        }
    }

    async fn run_reduce_only_probe(
        &self,
        instrument: &DeriveInstrument,
        instrument_name: &str,
        tif: DeriveTimeInForce,
        label: &str,
        outcome_name: &str,
        cancel_name: &str,
    ) {
        let spec = ProbeOrderSpec {
            limit_price: dec!(100),
            amount: dec!(0.1),
            side: DeriveOrderSide::Buy,
            reduce_only: true,
            tif,
            label,
        };

        let outcome = self.submit_signed_order(instrument, &spec).await;
        write_order_outcome(&self.out_dir, outcome_name, &outcome);
        self.cancel_if_open(instrument_name, &outcome, cancel_name)
            .await;
    }

    async fn run_reduce_only_probes(
        &self,
        spot_instrument: &DeriveInstrument,
    ) -> anyhow::Result<()> {
        for (tif, label, outcome_name, cancel_name) in [
            (
                DeriveTimeInForce::Gtc,
                "research-q7a-reduce-gtc",
                "q7a_spot_gtc_reduce_only",
                "q7a_cancel",
            ),
            (
                DeriveTimeInForce::Ioc,
                "research-q7b-reduce-ioc",
                "q7b_spot_ioc_reduce_only",
                "q7b_cancel",
            ),
        ] {
            tokio::time::sleep(POST_SUBMIT_DELAY).await;
            self.run_reduce_only_probe(
                spot_instrument,
                "ETH-USDC",
                tif,
                label,
                outcome_name,
                cancel_name,
            )
            .await;
        }

        tokio::time::sleep(POST_SUBMIT_DELAY).await;
        let perp_instruments = self
            .client
            .get_instruments("ETH", DeriveInstrumentType::Perp, false)
            .await
            .map_err(|e| anyhow::anyhow!("get_instruments ETH perp failed: {e}"))?;
        let perp = perp_instruments
            .into_iter()
            .find(|i| i.instrument_name == "ETH-PERP")
            .ok_or_else(|| anyhow::anyhow!("ETH-PERP not in instruments list"))?;

        self.run_reduce_only_probe(
            &perp,
            "ETH-PERP",
            DeriveTimeInForce::Ioc,
            "research-q7c-perp-ioc-reduce",
            "q7c_perp_ioc_reduce_only",
            "q7c_cancel",
        )
        .await;

        Ok(())
    }
}

fn parse_environment_from_args() -> anyhow::Result<DeriveEnvironment> {
    match env::args().nth(1).as_deref() {
        // Default to testnet for safety: callers must opt into mainnet explicitly.
        None | Some("testnet") => Ok(DeriveEnvironment::Testnet),
        Some("mainnet") => Ok(DeriveEnvironment::Mainnet),
        Some(other) => anyhow::bail!(
            "unknown environment '{other}'. Expected 'testnet' (default) or 'mainnet'"
        ),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    nautilus_common::logging::ensure_logging_initialized();

    let environment = parse_environment_from_args()?;

    let out_dir = PathBuf::from(match environment {
        DeriveEnvironment::Mainnet => "/tmp/derive_spot_probe_mainnet",
        DeriveEnvironment::Testnet => "/tmp/derive_spot_probe",
    });

    fs::create_dir_all(&out_dir)?;

    let session = ProbeSession::from_env(environment, out_dir)?;

    let instruments = session
        .client
        .get_instruments("ETH", DeriveInstrumentType::Erc20, false)
        .await
        .map_err(|e| anyhow::anyhow!("get_instruments ETH erc20 failed: {e}"))?;
    let instrument = instruments
        .into_iter()
        .find(|i| i.instrument_name == "ETH-USDC")
        .ok_or_else(|| anyhow::anyhow!("ETH-USDC not in instruments list"))?;
    fs::write(
        session.out_dir.join("instrument_eth_usdc.json"),
        serde_json::to_vec_pretty(&instrument)?,
    )?;
    log::info!(
        "ETH-USDC: tick={} min_amt={} maker_fee={} taker_fee={} base_fee={}",
        instrument.tick_size,
        instrument.minimum_amount,
        instrument.maker_fee_rate,
        instrument.taker_fee_rate,
        instrument.base_fee,
    );

    // Pre-trade book sanity: confirm we know the mid before signing so we
    // can guarantee the BUY price sits well below it. Mainnet has real
    // liquidity, so a far-OTM bid is the safest write probe.
    let ticker = session
        .client
        .get_ticker("ETH-USDC")
        .await
        .map_err(|e| anyhow::anyhow!("get_ticker ETH-USDC failed: {e}"))?;
    fs::write(
        session.out_dir.join("ticker_eth_usdc.json"),
        serde_json::to_vec_pretty(&ticker)?,
    )?;
    let index_price = ticker.index_price;
    log::warn!(
        "ETH-USDC ticker: index={index_price} best_bid={} best_ask={}",
        ticker.best_bid_price,
        ticker.best_ask_price,
    );

    // Limit BUY at 1% of the index price (e.g. ~$25 if ETH=$2500). Won't
    // fill unless ETH craters 100x in seconds; the order is cancelled within
    // ~1s of placement either way.
    let probe_price = round_down_to_tick(index_price / Decimal::from(100), instrument.tick_size)
        .max(instrument.tick_size);
    let probe_amount = instrument.minimum_amount;
    log::warn!("Submitting probe BUY at {probe_price} (index={index_price}) qty={probe_amount}");

    // Q4 / mainnet smoke: submit + cancel.
    let buy_spec = ProbeOrderSpec {
        limit_price: probe_price,
        amount: probe_amount,
        side: DeriveOrderSide::Buy,
        reduce_only: false,
        tif: DeriveTimeInForce::Gtc,
        label: "research-q4-buy",
    };

    let buy_response = session.submit_signed_order(&instrument, &buy_spec).await;
    write_order_outcome(&session.out_dir, "q4_submit_buy", &buy_response);

    if let Ok(order) = &buy_response {
        session
            .cancel_order_outcome("ETH-USDC", &order.order_id, "q4_cancel_buy")
            .await;
    }

    // Q7 reduce_only tests only on testnet: we already characterized the
    // venue's reduce_only error surface; rerunning on mainnet is wasted
    // signed traffic.
    if matches!(environment, DeriveEnvironment::Testnet) {
        session.run_reduce_only_probes(&instrument).await?;
    }

    // Safety belt: cancel_all spot orders on the subaccount.
    let cancel_all = session
        .client
        .cancel_all(
            &DeriveCancelAllParams::new(session.subaccount_id).with_instrument_name("ETH-USDC"),
        )
        .await
        .map(|_| json!({}))
        .map_err(|e| anyhow::anyhow!("{e}"));
    write_outcome(&session.out_dir, "safety_cancel_all", &cancel_all);

    log::warn!(
        "Spot research probe complete. Outputs under {}",
        session.out_dir.display()
    );
    Ok(())
}

fn round_down_to_tick(value: Decimal, tick: Decimal) -> Decimal {
    if tick <= Decimal::ZERO {
        return value;
    }

    (value / tick).floor() * tick
}

fn write_order_outcome(out_dir: &Path, name: &str, outcome: &anyhow::Result<DeriveOrder>) {
    let wrapped = outcome
        .as_ref()
        .map(|order| json!({"order": order, "trades": []}))
        .map_err(|e| anyhow::anyhow!("{e}"));
    write_outcome(out_dir, name, &wrapped);
}

fn write_outcome<T: Serialize>(out_dir: &Path, name: &str, outcome: &anyhow::Result<T>) {
    let payload = match outcome {
        Ok(value) => {
            log::info!("{name}: ok");
            json!({"ok": value})
        }
        Err(e) => {
            log::warn!("{name}: err={e}");
            json!({"err": e.to_string()})
        }
    };

    match serde_json::to_vec_pretty(&payload) {
        Ok(bytes) => {
            let path = out_dir.join(format!("{name}.json"));
            if let Err(e) = fs::write(&path, bytes) {
                log::warn!("Failed to write {}: {e}", path.display());
            }
        }
        Err(e) => log::warn!("Failed to serialize {name} outcome: {e}"),
    }
}
