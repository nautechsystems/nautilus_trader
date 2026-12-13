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

//! Canonical exec pipeline benches.
//!
//! `exec_pipeline` measures hashing, fixed-nonce Schnorr signing, and JSON rendering.
//! `credential_pipeline` measures signer preparation and wire payload assembly for both
//! key types. It also measures token creation, rendering, and hash formatting separately.
//!
//! Dispatch (cloid translation, terminal eviction, mass-status fan-out)
//! lives behind `pub(crate)` surfaces on Lighter and is exercised indirectly
//! by the `inbound_pipeline/order_status` and `inbound_pipeline/fill_report`
//! benches in `data.rs`.

mod common;

use std::hint::black_box;

use common::{CHAIN_ID, cancel_order_tx, fixed_k, fixed_sk};
use criterion::{
    BenchmarkGroup, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main,
    measurement::WallTime,
};
use nautilus_lighter::{
    common::{
        consts::LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX,
        credential::Credential,
        enums::{LighterGroupingType, LighterOrderType},
    },
    signing::{
        auth_token::build_auth_token_for,
        tx::{
            CancelOrderTxInfo, CreateGroupedOrdersTxInfo, CreateOrderTxInfo, L2TxAttributes,
            LighterTx, ModifyOrderTxInfo, OrderInfo, SignedTxPayload, TxContext, TxInfoJson,
            sign_tx,
        },
    },
};

fn limit_create_order() -> CreateOrderTxInfo {
    CreateOrderTxInfo {
        context: TxContext {
            account_index: 12345,
            api_key_index: 5,
            nonce: 100,
            expired_at: 1_777_809_907_000,
        },
        order: OrderInfo {
            market_index: 1,
            client_order_index: 7,
            base_amount: 1_000,
            price: 9_257_200,
            is_ask: false,
            order_type: 0,    // Limit
            time_in_force: 1, // GoodTillTime
            reduce_only: false,
            trigger_price: 0,
            order_expiry: 1_780_000_000_000,
        },
        attributes: integrator_attrs(),
    }
}

fn market_create_order() -> CreateOrderTxInfo {
    let mut tx = limit_create_order();
    tx.context.nonce = 101;
    tx.order.client_order_index = 8;
    tx.order.order_type = 1; // Market
    tx.order.time_in_force = 0; // ImmediateOrCancel
    tx.order.order_expiry = 0;
    tx
}

fn stop_market_create_order() -> CreateOrderTxInfo {
    let mut tx = limit_create_order();
    tx.context.nonce = 102;
    tx.order.client_order_index = 9;
    tx.order.is_ask = true;
    tx.order.order_type = 2; // StopLoss
    tx.order.trigger_price = 9_000_000;
    tx
}

fn modify_order_tx() -> ModifyOrderTxInfo {
    ModifyOrderTxInfo {
        context: TxContext {
            account_index: 12345,
            api_key_index: 5,
            nonce: 110,
            expired_at: 1_777_809_907_000,
        },
        market_index: 1,
        index: 281_476_929_510_110,
        base_amount: 1_100,
        price: 9_257_300,
        trigger_price: 0,
        attributes: integrator_attrs(),
    }
}

fn cancel_tx_for_bench() -> CancelOrderTxInfo {
    let mut tx = cancel_order_tx();
    tx.context.nonce = 120;
    tx.index = 281_476_929_510_110;
    tx
}

fn bench_submit_market(c: &mut Criterion) {
    let sk = fixed_sk();
    let k = fixed_k();
    let tx = market_create_order();

    let mut group = c.benchmark_group("exec_pipeline");
    group.throughput(Throughput::Elements(1));
    group.bench_function("submit_market", |b| {
        b.iter(|| {
            let signed = sign_tx(black_box(&tx), CHAIN_ID, &sk, k)
                .expect("benchmark transaction attributes are valid");
            let json = TxInfoJson::create_order(&tx, &signed).unwrap();
            black_box(json);
        });
    });

    group.finish();
}

fn bench_submit_limit(c: &mut Criterion) {
    let sk = fixed_sk();
    let k = fixed_k();
    let tx = limit_create_order();

    let mut group = c.benchmark_group("exec_pipeline");
    group.throughput(Throughput::Elements(1));
    group.bench_function("submit_limit", |b| {
        b.iter(|| {
            let signed = sign_tx(black_box(&tx), CHAIN_ID, &sk, k)
                .expect("benchmark transaction attributes are valid");
            let json = TxInfoJson::create_order(&tx, &signed).unwrap();
            black_box(json);
        });
    });

    group.finish();
}

fn bench_submit_stop_market(c: &mut Criterion) {
    let sk = fixed_sk();
    let k = fixed_k();
    let tx = stop_market_create_order();

    let mut group = c.benchmark_group("exec_pipeline");
    group.throughput(Throughput::Elements(1));
    group.bench_function("submit_stop_market", |b| {
        b.iter(|| {
            let signed = sign_tx(black_box(&tx), CHAIN_ID, &sk, k)
                .expect("benchmark transaction attributes are valid");
            let json = TxInfoJson::create_order(&tx, &signed).unwrap();
            black_box(json);
        });
    });

    group.finish();
}

fn bench_cancel(c: &mut Criterion) {
    let sk = fixed_sk();
    let k = fixed_k();
    let tx = cancel_tx_for_bench();

    let mut group = c.benchmark_group("exec_pipeline");
    group.throughput(Throughput::Elements(1));
    group.bench_function("cancel", |b| {
        b.iter(|| {
            let signed = sign_tx(black_box(&tx), CHAIN_ID, &sk, k)
                .expect("benchmark transaction attributes are valid");
            let json = TxInfoJson::cancel_order(&tx, &signed).unwrap();
            black_box(json);
        });
    });

    group.finish();
}

fn bench_modify(c: &mut Criterion) {
    let sk = fixed_sk();
    let k = fixed_k();
    let tx = modify_order_tx();

    let mut group = c.benchmark_group("exec_pipeline");
    group.throughput(Throughput::Elements(1));
    group.bench_function("modify", |b| {
        b.iter(|| {
            let signed = sign_tx(black_box(&tx), CHAIN_ID, &sk, k)
                .expect("benchmark transaction attributes are valid");
            let json = TxInfoJson::modify_order(&tx, &signed).unwrap();
            black_box(json);
        });
    });

    group.finish();
}

fn integrator_attrs() -> L2TxAttributes {
    L2TxAttributes {
        integrator_account_index: LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX,
        integrator_taker_fee: 0,
        integrator_maker_fee: 0,
        skip_nonce: 0,
        ..Default::default()
    }
}

fn bench_credential_pipeline(c: &mut Criterion) {
    let create = limit_create_order();
    let mut stop = stop_market_create_order().order;
    stop.order_type = LighterOrderType::StopLossLimit as u8;
    stop.reduce_only = true;

    let take_profit = OrderInfo {
        client_order_index: stop.client_order_index + 1,
        price: 9_600_000,
        order_type: LighterOrderType::TakeProfitLimit as u8,
        trigger_price: 9_600_000,
        ..stop
    };

    let grouped = CreateGroupedOrdersTxInfo {
        context: create.context,
        grouping_type: LighterGroupingType::OneCancelsTheOther,
        orders: vec![stop, take_profit],
        attributes: create.attributes,
    };

    let modify = modify_order_tx();
    let cancel = cancel_tx_for_bench();

    let schnorr_key = nautilus_core::hex::encode(fixed_sk().to_le_bytes());
    let ecdsa_key = format!("{:064x}", 1);
    let mut group = c.benchmark_group("credential_pipeline");
    group.throughput(Throughput::Elements(1));

    for (scheme, key) in [("schnorr", schnorr_key), ("ecdsa", ecdsa_key)] {
        let credential =
            Credential::new(5, key, 12_345).expect("synthetic benchmark credential is valid");
        bench_signed_payload(
            &mut group,
            scheme,
            "create",
            &credential,
            &create,
            TxInfoJson::create_order,
        );
        bench_signed_payload(
            &mut group,
            scheme,
            "grouped",
            &credential,
            &grouped,
            TxInfoJson::create_grouped_orders,
        );
        bench_signed_payload(
            &mut group,
            scheme,
            "modify",
            &credential,
            &modify,
            TxInfoJson::modify_order,
        );
        bench_signed_payload(
            &mut group,
            scheme,
            "cancel",
            &credential,
            &cancel,
            TxInfoJson::cancel_order,
        );
        group.bench_function(BenchmarkId::new("auth_token", scheme), |b| {
            b.iter(|| {
                black_box(
                    build_auth_token_for(black_box(&credential))
                        .expect("mint benchmark auth token"),
                )
            });
        });

        let signed = sign_for_benchmark(&credential, &create);
        group.bench_function(BenchmarkId::new("render_create", scheme), |b| {
            b.iter(|| {
                black_box(TxInfoJson::create_order(black_box(&create), black_box(&signed)).unwrap())
            });
        });

        group.bench_function(BenchmarkId::new("hash_hex", scheme), |b| {
            b.iter(|| black_box(black_box(&signed).tx_hash_hex()));
        });
    }

    group.finish();
}

fn bench_signed_payload<T: LighterTx>(
    group: &mut BenchmarkGroup<'_, WallTime>,
    scheme: &str,
    operation: &str,
    credential: &Credential,
    tx: &T,
    render: impl Fn(&T, &SignedTxPayload) -> anyhow::Result<String>,
) {
    let signed = sign_for_benchmark(credential, tx);
    let sample = serde_json::from_str::<serde_json::Value>(
        &render(tx, &signed).expect("benchmark attributes are valid"),
    )
    .expect("benchmark payload is valid JSON");
    let signature = sample["Sig"].as_str().expect("signature is a string");

    let signature_len = if scheme == "ecdsa" { 88 } else { 108 };
    assert_eq!(signature.len(), signature_len);
    assert_eq!(signed.tx_hash_hex().len(), 80);

    group.bench_function(BenchmarkId::new(operation, scheme), |b| {
        b.iter(|| {
            let tx = black_box(tx);
            let signed = sign_for_benchmark(black_box(credential), tx);
            let payload = serde_json::value::RawValue::from_string(
                render(tx, &signed).expect("benchmark attributes are valid"),
            )
            .expect("benchmark payload is valid JSON");
            black_box((payload, signed.tx_hash_hex()));
        });
    });
}

#[inline]
fn sign_for_benchmark<T: LighterTx>(credential: &Credential, tx: &T) -> SignedTxPayload {
    credential
        .tx_signer()
        .expect("prepare benchmark signer")
        .sign(tx, CHAIN_ID)
        .expect("sign benchmark transaction")
}

criterion_group!(
    benches,
    bench_submit_market,
    bench_submit_limit,
    bench_submit_stop_market,
    bench_cancel,
    bench_modify,
    bench_credential_pipeline,
);
criterion_main!(benches);
