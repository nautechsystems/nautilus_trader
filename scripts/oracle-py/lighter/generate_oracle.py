#!/usr/bin/env python3
# -------------------------------------------------------------------------------------------------
#  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
#  https://nautechsystems.io
#
#  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
#  You may not use this file except in compliance with the License.
#  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
#
#  Unless required by applicable law or agreed to in writing, software
#  distributed under the License is distributed on an "AS IS" BASIS,
#  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
#  See the License for the specific language governing permissions and
#  limitations under the License.
# -------------------------------------------------------------------------------------------------
"""
Layer 2 oracle for the Lighter L2 tx signer.

Loads the compiled signer released by `lighter-go`, runs it against
deterministic inputs covering the trading-critical L2 tx types, and writes a JSON
fixture consumed by `signing/tx/encode.rs` tests.

The signer's `SignedHash` is a deterministic Poseidon2 hash over the tx body elements.
The signature itself uses a randomly sampled nonce `k`, so signature bytes vary between
runs; the fixture is regenerated when the signer pin moves and the tests treat `sig` as
a single valid witness rather than an equality target.

"""

from __future__ import annotations

import argparse
import base64
import ctypes
import json
import sys
from pathlib import Path


CHAIN_ID_TESTNET = 300
UPSTREAM_VERSION = "1.0.12"
UPSTREAM_REVISION = "324c93b067f24ede24918f3ac10663605d5f11c3"
MARKET_INDICES = (0, 40_000, 1 << 32, (1 << 48) - 1)

# Tx type discriminants, mirrored from the lighter-go constants.
TX_TYPE_L2_CREATE_ORDER = 14
TX_TYPE_L2_CREATE_GROUPED_ORDERS = 28
TX_TYPE_L2_CANCEL_ORDER = 15
TX_TYPE_L2_CANCEL_ALL_ORDERS = 16
TX_TYPE_L2_MODIFY_ORDER = 17
TX_TYPE_L2_UPDATE_LEVERAGE = 20
TX_TYPE_L2_APPROVE_INTEGRATOR = 45

GROUPING_TYPE_OTO = 1
GROUPING_TYPE_OCO = 2
GROUPING_TYPE_OTOCO = 3
SELF_TRADE_BEHAVIOR_EXPIRE_MAKER = 0
SELF_TRADE_BEHAVIOR_REDUCE = 3
SELF_TRADE_EQUALITY_ACCOUNT_INDEX = 0
SELF_TRADE_EQUALITY_MASTER_ACCOUNT_INDEX = 1


class SignedTxResponse(ctypes.Structure):
    """
    Mirror the signer's signed-transaction response FFI struct.
    """

    _fields_ = [
        ("txType", ctypes.c_uint8),
        ("txInfo", ctypes.c_void_p),
        ("txHash", ctypes.c_void_p),
        ("messageToSign", ctypes.c_void_p),
        ("err", ctypes.c_void_p),
    ]


class CreateOrderTxReq(ctypes.Structure):
    """
    Per-order body accepted by the grouped-order signer.
    """

    _fields_ = [
        ("MarketIndex", ctypes.c_longlong),
        ("ClientOrderIndex", ctypes.c_longlong),
        ("BaseAmount", ctypes.c_longlong),
        ("Price", ctypes.c_uint32),
        ("IsAsk", ctypes.c_uint8),
        ("Type", ctypes.c_uint8),
        ("TimeInForce", ctypes.c_uint8),
        ("ReduceOnly", ctypes.c_uint8),
        ("TriggerPrice", ctypes.c_uint32),
        ("OrderExpiry", ctypes.c_longlong),
    ]


class StrOrErr(ctypes.Structure):
    """
    Mirror the signer's string-or-error result FFI struct.
    """

    _fields_ = [("str", ctypes.c_void_p), ("err", ctypes.c_void_p)]


def take_str(lib: ctypes.CDLL, ptr: int | None) -> str | None:
    """
    Drain a Go-allocated C string and free the underlying buffer.
    """
    if not ptr:
        return None
    s = ctypes.string_at(ptr).decode("utf-8")
    lib.Free(ptr)
    return s


def setup_lib(path: Path) -> ctypes.CDLL:
    """
    Load the signer shared library and bind every FFI signature used.
    """
    lib = ctypes.CDLL(str(path))

    lib.CreateClient.argtypes = [
        ctypes.c_char_p,
        ctypes.c_char_p,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_longlong,
    ]

    lib.CreateClient.restype = ctypes.c_void_p

    lib.SignCreateOrder.argtypes = [
        ctypes.c_longlong,
        ctypes.c_longlong,
        ctypes.c_longlong,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_longlong,
        ctypes.c_longlong,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_uint8,
        ctypes.c_uint8,
        ctypes.c_uint8,
        ctypes.c_longlong,
        ctypes.c_int,
        ctypes.c_longlong,
    ]

    lib.SignCreateOrder.restype = SignedTxResponse

    lib.SignCreateGroupedOrders.argtypes = [
        ctypes.c_uint8,
        ctypes.POINTER(CreateOrderTxReq),
        ctypes.c_int,
        ctypes.c_longlong,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_uint8,
        ctypes.c_uint8,
        ctypes.c_uint8,
        ctypes.c_longlong,
        ctypes.c_int,
        ctypes.c_longlong,
    ]

    lib.SignCreateGroupedOrders.restype = SignedTxResponse

    lib.SignCancelOrder.argtypes = [
        ctypes.c_longlong,
        ctypes.c_longlong,
        ctypes.c_uint8,
        ctypes.c_longlong,
        ctypes.c_int,
        ctypes.c_longlong,
    ]

    lib.SignCancelOrder.restype = SignedTxResponse

    lib.SignModifyOrder.argtypes = [
        ctypes.c_longlong,
        ctypes.c_longlong,
        ctypes.c_longlong,
        ctypes.c_longlong,
        ctypes.c_longlong,
        ctypes.c_longlong,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_uint8,
        ctypes.c_uint8,
        ctypes.c_uint8,
        ctypes.c_longlong,
        ctypes.c_longlong,  # order_version (added in Python SDK 1.1.3)
        ctypes.c_int,
        ctypes.c_longlong,
    ]

    lib.SignModifyOrder.restype = SignedTxResponse

    lib.SignCancelAllOrders.argtypes = [
        ctypes.c_int,
        ctypes.c_longlong,
        ctypes.c_longlong,
        ctypes.c_uint8,
        ctypes.c_longlong,
        ctypes.c_int,
        ctypes.c_longlong,
    ]

    lib.SignCancelAllOrders.restype = SignedTxResponse

    lib.SignUpdateLeverage.argtypes = [
        ctypes.c_longlong,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_uint8,
        ctypes.c_longlong,
        ctypes.c_int,
        ctypes.c_longlong,
    ]

    lib.SignUpdateLeverage.restype = SignedTxResponse

    lib.SignApproveIntegrator.argtypes = [
        ctypes.c_longlong,
        ctypes.c_uint32,
        ctypes.c_uint32,
        ctypes.c_uint32,
        ctypes.c_uint32,
        ctypes.c_longlong,
        ctypes.c_uint8,
        ctypes.c_longlong,
        ctypes.c_int,
        ctypes.c_longlong,
    ]

    lib.SignApproveIntegrator.restype = SignedTxResponse

    lib.CreateAuthToken.argtypes = [
        ctypes.c_longlong,
        ctypes.c_int,
        ctypes.c_longlong,
    ]

    lib.CreateAuthToken.restype = StrOrErr

    lib.Free.argtypes = [ctypes.c_void_p]
    lib.Free.restype = None
    return lib


def decode(lib: ctypes.CDLL, resp: SignedTxResponse) -> dict:
    """
    Decode a signed-tx response into its fixture fields.
    """
    err = take_str(lib, resp.err)
    info = take_str(lib, resp.txInfo)
    tx_hash = take_str(lib, resp.txHash)
    take_str(lib, resp.messageToSign)

    if err:
        raise RuntimeError(f"signer returned error: {err}")

    if info is None or tx_hash is None:
        raise RuntimeError("signer returned empty tx_info/tx_hash")
    parsed = json.loads(info)
    sig_b64 = parsed["Sig"]
    sig_hex = base64.b64decode(sig_b64).hex()

    return {
        "tx_type": resp.txType,
        "tx_info": info,
        "tx_info_decoded": parsed,
        "tx_hash": tx_hash,
        "sig": sig_hex,
    }


def decode_expected(lib: ctypes.CDLL, resp: SignedTxResponse, expected_tx_type: int) -> dict:
    """
    Decode a signed-tx response and check its tx type discriminant.
    """
    decoded = decode(lib, resp)
    if decoded["tx_type"] != expected_tx_type:
        raise RuntimeError(
            f"signer returned tx type {decoded['tx_type']}, expected {expected_tx_type}",
        )
    return decoded


def fixed_private_key() -> str:
    """
    Return the deterministic 40-byte private key shared by all vectors.
    """
    # 40-byte (80-hex) deterministic key. Bytes are arbitrary but non-trivial
    # so every limb of the underlying scalar takes a non-zero value.
    return "0b8e0f63c24d8baacd9d29ad4e9a4b73c4a8d2bb8b16dc4fa9d7c2e1d3a8b1f0e8d3a4c5b6e7f001"


def derived_public_key_hex(lib: ctypes.CDLL, sk_hex: str) -> str:
    """
    Re-run the signer once to harvest the matching public-key bytes.

    The compiled signer does not export PubKey directly to Python, but every signed tx
    response embeds the pubkey-derived `tx_hash`, and the signer accepts the same
    private key in `CreateClient`. We capture the pubkey by signing a throwaway tx and
    decoding it, but a simpler path is to just bake the public key recovered from the
    curve-side fixtures into the fixture file. To keep this script self-contained we
    instead compute the pubkey out-of-band and the caller passes it in.

    """
    raise NotImplementedError("PublicKey derivation is performed in Rust at fixture-load time")


def gen_create_order(lib: ctypes.CDLL, ctx: dict, fields: dict) -> dict:
    """
    Sign a create-order tx and decode it against the expected tx type.
    """
    resp = lib.SignCreateOrder(
        fields["market_index"],
        fields["client_order_index"],
        fields["base_amount"],
        fields["price"],
        int(fields["is_ask"]),
        fields["order_type"],
        fields["time_in_force"],
        int(fields["reduce_only"]),
        fields["trigger_price"],
        fields["order_expiry"],
        fields["integrator_account_index"],
        fields["integrator_taker_fee"],
        fields["integrator_maker_fee"],
        fields.get("self_trade_behavior_mode", SELF_TRADE_BEHAVIOR_EXPIRE_MAKER),
        fields.get("self_trade_equality_mode", SELF_TRADE_EQUALITY_ACCOUNT_INDEX),
        fields["skip_nonce"],
        ctx["nonce"],
        ctx["api_key_index"],
        ctx["account_index"],
    )

    return decode_expected(lib, resp, TX_TYPE_L2_CREATE_ORDER)


def gen_cancel_order(lib: ctypes.CDLL, ctx: dict, fields: dict) -> dict:
    """
    Sign a cancel-order tx and decode it against the expected tx type.
    """
    resp = lib.SignCancelOrder(
        fields["market_index"],
        fields["index"],
        fields["skip_nonce"],
        ctx["nonce"],
        ctx["api_key_index"],
        ctx["account_index"],
    )

    return decode_expected(lib, resp, TX_TYPE_L2_CANCEL_ORDER)


def gen_modify_order(lib: ctypes.CDLL, ctx: dict, fields: dict) -> dict:
    """
    Sign a modify-order tx and decode it against the expected tx type.
    """
    resp = lib.SignModifyOrder(
        fields["market_index"],
        fields["index"],
        fields["base_amount"],
        fields["price"],
        fields["trigger_price"],
        fields["integrator_account_index"],
        fields["integrator_taker_fee"],
        fields["integrator_maker_fee"],
        fields.get("self_trade_behavior_mode", SELF_TRADE_BEHAVIOR_EXPIRE_MAKER),
        fields.get("self_trade_equality_mode", SELF_TRADE_EQUALITY_ACCOUNT_INDEX),
        fields["skip_nonce"],
        ctx["nonce"],
        fields.get("order_version", 0),
        ctx["api_key_index"],
        ctx["account_index"],
    )

    return decode_expected(lib, resp, TX_TYPE_L2_MODIFY_ORDER)


def gen_cancel_all_orders(lib: ctypes.CDLL, ctx: dict, fields: dict) -> dict:
    """
    Sign a cancel-all-orders tx and decode it against the expected tx type.
    """
    resp = lib.SignCancelAllOrders(
        fields["time_in_force"],
        fields["scheduled_time_ms"],
        fields["cancel_all_market_index"],
        fields["skip_nonce"],
        ctx["nonce"],
        ctx["api_key_index"],
        ctx["account_index"],
    )

    return decode_expected(lib, resp, TX_TYPE_L2_CANCEL_ALL_ORDERS)


def gen_update_leverage(lib: ctypes.CDLL, ctx: dict, fields: dict) -> dict:
    """
    Sign an update-leverage tx and decode it against the expected tx type.
    """
    resp = lib.SignUpdateLeverage(
        fields["market_index"],
        fields["initial_margin_fraction"],
        fields["margin_mode"],
        fields["skip_nonce"],
        ctx["nonce"],
        ctx["api_key_index"],
        ctx["account_index"],
    )

    return decode_expected(lib, resp, TX_TYPE_L2_UPDATE_LEVERAGE)


def gen_approve_integrator(lib: ctypes.CDLL, ctx: dict, fields: dict) -> dict:
    """
    Sign an approve-integrator tx and decode it against the expected tx type.
    """
    resp = lib.SignApproveIntegrator(
        fields["integrator_account_index"],
        fields["max_perps_taker_fee"],
        fields["max_perps_maker_fee"],
        fields["max_spot_taker_fee"],
        fields["max_spot_maker_fee"],
        fields["approval_expiry"],
        fields["skip_nonce"],
        ctx["nonce"],
        ctx["api_key_index"],
        ctx["account_index"],
    )

    return decode_expected(lib, resp, TX_TYPE_L2_APPROVE_INTEGRATOR)


def gen_auth_token(lib: ctypes.CDLL, deadline: int, api_key_index: int, account_index: int) -> str:
    """
    Drive the compiled signer's `CreateAuthToken` for a single deadline.

    `CreateAuthToken(deadline, api_key_index, account_index)` returns the serialized
    `"{message}:{hex(sig)}"` string. The signer reuses the client handle established by
    `CreateClient`, so the caller must run that first.

    """
    resp = lib.CreateAuthToken(deadline, api_key_index, account_index)
    err = take_str(lib, resp.err)
    token = take_str(lib, resp.str)

    if err:
        raise RuntimeError(f"CreateAuthToken returned error: {err}")

    if token is None:
        raise RuntimeError("CreateAuthToken returned empty token")
    return token


def build_auth_vectors(
    lib: ctypes.CDLL,
    sk_hex: str,
    chain_id: int,
    account_index: int,
    seeded_api_key: int,
) -> list[dict]:
    """
    Generate auth-token vectors at fixed deadlines under the seeded signer.

    Each entry pins the inputs that drove the compiled signer's `CreateAuthToken` plus the
    resulting token string. The Rust side recomputes the digest from `message` and
    verifies the embedded signature under the public key derived from `sk` to gate
    behavioral equivalence.

    The compiled signer requires a `CreateClient` call for every `(api_key_index,
    account_index)` pair before signing; the seeded key is reused for the other vectors
    so the script does not need to re-initialize per case.

    """
    fixed_deadlines = [
        # Wide spread of deadlines so distinct ASCII chunks appear in the
        # canonical-byte preimage; api_key_index stays on the seeded slot.
        1_700_000_000,
        1_777_809_907,
        1_999_999_999,
        1_111_111_111,
        1_234_567_890,
    ]

    vectors: list[dict] = []

    for deadline in fixed_deadlines:
        token = gen_auth_token(lib, deadline, seeded_api_key, account_index)
        vectors.append(
            {
                "sk": sk_hex,
                "account_index": account_index,
                "api_key_index": seeded_api_key,
                "deadline": deadline,
                "token": token,
            },
        )

    # Add one vector under a distinct api_key_index to cover the second-limb
    # path. `CreateClient` is required per (api_key, account) pair.
    extra_api_key = 0

    err = lib.CreateClient(
        b"https://placeholder",
        sk_hex.encode("ascii"),
        chain_id,
        extra_api_key,
        account_index,
    )

    err_s = take_str(lib, err)
    if err_s:
        raise RuntimeError(f"CreateClient(api_key={extra_api_key}) failed: {err_s}")
    extra_deadline = 1_888_888_888
    token = gen_auth_token(lib, extra_deadline, extra_api_key, account_index)
    vectors.append(
        {
            "sk": sk_hex,
            "account_index": account_index,
            "api_key_index": extra_api_key,
            "deadline": extra_deadline,
            "token": token,
        },
    )

    return vectors


def write_auth_oracle(
    lib: ctypes.CDLL,
    sk_hex: str,
    chain_id: int,
    account_index: int,
    seeded_api_key: int,
    out_path: Path,
) -> int:
    """
    Generate the auth-token vectors and write their JSON fixture.
    """
    vectors = build_auth_vectors(lib, sk_hex, chain_id, account_index, seeded_api_key)

    payload = {
        "metadata": {
            "license": "Apache-2.0 (lighter-go repository; compiled signer binary)",
            "primitive": "lighter_auth_token",
            "source": "github.com/elliottech/lighter-go",
            "upstream_version": UPSTREAM_VERSION,
            "upstream_revision": UPSTREAM_REVISION,
            "note": (
                "Sig is non-deterministic (random k); the Rust side verifies "
                "each oracle token under the derived pubkey rather than "
                "asserting byte equality on the sig."
            ),
        },
        "vectors": vectors,
    }

    out_path.parent.mkdir(parents=True, exist_ok=True)
    with out_path.open("w", encoding="utf-8") as f:
        json.dump(payload, f, indent=2)
        f.write("\n")
    print(f"wrote {len(vectors)} auth-token vectors to {out_path}")
    return len(vectors)


def build_vector(kind: str, ctx: dict, fields: dict, sig_resp: dict) -> dict:
    """
    Assemble one fixture vector from its context, fields, and signer response.
    """
    return {
        "kind": kind,
        "chain_id": ctx["chain_id"],
        "sk": ctx["private_key"],
        "account_index": ctx["account_index"],
        "api_key_index": ctx["api_key_index"],
        "nonce": ctx["nonce"],
        "fields": fields,
        "tx_type": sig_resp["tx_type"],
        "tx_info": sig_resp["tx_info"],
        "tx_hash": sig_resp["tx_hash"],
        "sig": sig_resp["sig"],
        # Re-export the parsed ExpiredAt because the compiled signer auto-fills
        # it from wall-clock time inside the FFI; the Rust side reads it back
        # to reconstruct the same hash preimage.
        "expired_at": sig_resp["tx_info_decoded"]["ExpiredAt"],
    }


def main() -> int:
    """
    Generate all vectors and write the fixtures.
    """
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--signer",
        type=Path,
        required=True,
        help="path to the lighter-signer-*.{so,dylib,dll}",
    )
    parser.add_argument(
        "--out",
        type=Path,
        required=True,
        help="output JSON fixture path for the L2 tx oracle",
    )
    parser.add_argument(
        "--auth-out",
        type=Path,
        default=None,
        help="optional output path for the auth-token oracle fixture",
    )
    parser.add_argument("--grouped-out", type=Path, help="optional grouped-order oracle fixture")
    parser.add_argument(
        "--cancel-all-out",
        type=Path,
        help="optional account cancellation oracle fixture",
    )
    parser.add_argument(
        "--self-trade-out",
        type=Path,
        help="optional self-trade attribute oracle fixture",
    )
    args = parser.parse_args()

    lib = setup_lib(args.signer)
    sk = fixed_private_key()
    chain_id = CHAIN_ID_TESTNET
    account_index = 12345
    api_key_index = 5

    err = lib.CreateClient(
        b"https://placeholder",
        sk.encode("ascii"),
        chain_id,
        api_key_index,
        account_index,
    )

    err_s = take_str(lib, err)
    if err_s:
        print(f"CreateClient failed: {err_s}", file=sys.stderr)
        return 1

    base_ctx = {
        "chain_id": chain_id,
        "private_key": sk,
        "account_index": account_index,
        "api_key_index": api_key_index,
    }

    vectors = build_tx_vectors(lib, base_ctx)

    payload = {
        "metadata": {
            "license": "Apache-2.0 (lighter-go repository; compiled signer binary)",
            "primitive": "lighter_l2_tx",
            "source": "github.com/elliottech/lighter-go",
            "upstream_version": UPSTREAM_VERSION,
            "upstream_revision": UPSTREAM_REVISION,
            "note": (
                "Sig is non-deterministic (random k); tx_hash and tx_info "
                "carry deterministic byte equality targets."
            ),
        },
        "vectors": vectors,
    }

    args.out.parent.mkdir(parents=True, exist_ok=True)
    with args.out.open("w", encoding="utf-8") as f:
        json.dump(payload, f, indent=2)
        f.write("\n")
    print(f"wrote {len(vectors)} vectors to {args.out}")
    if args.self_trade_out is not None:
        create_fields = next(v["fields"] for v in vectors if v["kind"] == "create_order")

        self_trade_payload = {
            **payload,
            "vectors": build_self_trade_vectors(lib, base_ctx, create_fields),
        }

        args.self_trade_out.parent.mkdir(parents=True, exist_ok=True)
        args.self_trade_out.write_text(
            json.dumps(self_trade_payload, indent=2) + "\n",
            encoding="utf-8",
        )
        print(
            f"wrote {len(self_trade_payload['vectors'])} self-trade vectors "
            f"to {args.self_trade_out}",
        )

    if args.grouped_out is not None:
        payload["vectors"] = build_grouped_tx_vectors(lib, base_ctx)
        args.grouped_out.parent.mkdir(parents=True, exist_ok=True)
        args.grouped_out.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
        print(f"wrote {len(payload['vectors'])} grouped vectors to {args.grouped_out}")

    if args.auth_out is not None:
        write_auth_oracle(lib, sk, chain_id, account_index, api_key_index, args.auth_out)

    if args.cancel_all_out is not None:
        payload["vectors"] = build_cancel_all_vectors(lib, base_ctx)
        args.cancel_all_out.parent.mkdir(parents=True, exist_ok=True)
        args.cancel_all_out.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
        print(f"wrote {len(payload['vectors'])} cancellation vectors to {args.cancel_all_out}")

    return 0


def build_cancel_all_vectors(lib: ctypes.CDLL, base_ctx: dict) -> list[dict]:
    """
    Generate immediate, scheduled, and abort-scheduled account cancellation vectors.
    """
    vectors = []

    for time_in_force, scheduled_time_ms in ((0, 0), (1, 1_999_999_123_456), (2, 0)):
        ctx = {**base_ctx, "nonce": 61 + time_in_force}

        fields = {
            "time_in_force": time_in_force,
            "scheduled_time_ms": scheduled_time_ms,
            "cancel_all_market_index": 255,
            "skip_nonce": 0,
        }

        decoded = gen_cancel_all_orders(lib, ctx, fields)
        vectors.append(build_vector("cancel_all_orders", ctx, fields, decoded))
    return vectors


def build_order_attributes_vectors(lib: ctypes.CDLL, base_ctx: dict) -> list[dict]:
    """
    Generate versioned modifications and immediate market-filtered cancellations.
    """
    vectors = []
    for version, integrator in ((42, 0), (173, 723_813), ((1 << 48) - 1, 0)):
        ctx = {**base_ctx, "nonce": 80 + len(vectors)}

        fields = {
            "market_index": 4098,
            "index": 129678,
            "base_amount": 100,
            "price": 238_116,
            "trigger_price": 0,
            "integrator_account_index": integrator,
            "integrator_taker_fee": 0,
            "integrator_maker_fee": 0,
            "skip_nonce": 0,
            "order_version": version,
        }

        vectors.append(
            build_vector("modify_order", ctx, fields, gen_modify_order(lib, ctx, fields)),
        )

    for market in (0, 4098, 255, (1 << 48) - 1):
        ctx = {**base_ctx, "nonce": 80 + len(vectors)}

        fields = {
            "time_in_force": 0,
            "scheduled_time_ms": 0,
            "cancel_all_market_index": market,
            "skip_nonce": 0,
        }

        decoded = gen_cancel_all_orders(lib, ctx, fields)
        vectors.append(build_vector("cancel_all_orders", ctx, fields, decoded))
    return vectors


def build_grouped_tx_vectors(lib: ctypes.CDLL, base_ctx: dict) -> list[dict]:
    """
    Generate OTO, OCO, and OTOCO bodies with distinct fields and attributes.
    """
    expiry = 1_999_999_999_000
    parent = CreateOrderTxReq(0, 301, 1000, 405000, 0, 0, 1, 0, 0, expiry)
    take_profit = CreateOrderTxReq(0, 302, 0, 419000, 1, 5, 1, 1, 420000, expiry)
    stop_loss = CreateOrderTxReq(0, 303, 0, 379000, 1, 3, 1, 1, 380000, expiry)
    vectors = []

    for market_index in MARKET_INDICES:
        for order in (parent, take_profit, stop_loss):
            order.MarketIndex = market_index

        for grouping in (GROUPING_TYPE_OTO, GROUPING_TYPE_OCO, GROUPING_TYPE_OTOCO):
            siblings = [take_profit, stop_loss]
            if grouping == GROUPING_TYPE_OTO:
                orders = [parent, stop_loss]
            elif grouping == GROUPING_TYPE_OCO:
                orders = [CreateOrderTxReq.from_buffer_copy(order) for order in siblings]
                for order in orders:
                    order.BaseAmount = 1000
            else:
                orders = [parent, *siblings]
            bodies = (CreateOrderTxReq * len(orders))(*orders)

            for attributes in (False, True):
                ctx = {**base_ctx, "nonce": 30 + grouping * 2 + int(attributes)}
                integrator = 190 if attributes else 0

                response = lib.SignCreateGroupedOrders(
                    grouping,
                    bodies,
                    len(orders),
                    integrator,
                    2 if attributes else 0,
                    3 if attributes else 0,
                    0,
                    0,
                    int(attributes),
                    ctx["nonce"],
                    ctx["api_key_index"],
                    ctx["account_index"],
                )

                decoded = decode_expected(lib, response, TX_TYPE_L2_CREATE_GROUPED_ORDERS)

                fields = {
                    "grouping_type": grouping,
                    "orders": decoded["tx_info_decoded"]["Orders"],
                    "integrator_account_index": integrator,
                    "integrator_taker_fee": 2 if attributes else 0,
                    "integrator_maker_fee": 3 if attributes else 0,
                    "skip_nonce": int(attributes),
                }

                vectors.append(build_vector("create_grouped_orders", ctx, fields, decoded))
    return vectors


def _widened_tx_vectors(
    lib: ctypes.CDLL,
    base_ctx: dict,
    create_fields: dict,
    modify_fields: dict,
) -> list[dict]:
    vectors: list[dict] = []

    fields_by_kind = (
        ("create_order", {**create_fields, "client_order_index": 300}, gen_create_order),
        ("cancel_order", {"index": 300, "skip_nonce": 0}, gen_cancel_order),
        ("modify_order", {**modify_fields, "index": 300}, gen_modify_order),
        (
            "update_leverage",
            {"initial_margin_fraction": 500, "margin_mode": 1, "skip_nonce": 0},
            gen_update_leverage,
        ),
    )

    # 4095 samples the widened allocation; 32767 pins the legacy i16 maximum
    for market_index in (4095, 32767, *MARKET_INDICES[1:]):
        for kind, template, generate in fields_by_kind:
            ctx = {**base_ctx, "nonce": 17 + len(vectors)}
            fields = {**template, "market_index": market_index}
            vectors.append(build_vector(kind, ctx, fields, generate(lib, ctx, fields)))
    return vectors


def build_tx_vectors(lib: ctypes.CDLL, base_ctx: dict) -> list[dict]:
    """
    Assemble the L2 tx vectors in deterministic nonce order.
    """
    vectors: list[dict] = []

    # CreateOrder: limit GTT, sell 0.1 ETH at 4050 USDC.
    create_fields = {
        "market_index": 0,
        "client_order_index": 123,
        "base_amount": 1_000,
        "price": 405_000,
        "is_ask": True,
        "order_type": 0,
        "time_in_force": 1,
        "reduce_only": False,
        "trigger_price": 0,
        "order_expiry": 1_735_689_600_000,
        "integrator_account_index": 0,
        "integrator_taker_fee": 0,
        "integrator_maker_fee": 0,
        "skip_nonce": 0,
    }

    ctx = {**base_ctx, "nonce": 0}
    vectors.append(
        build_vector(
            "create_order",
            ctx,
            create_fields,
            gen_create_order(lib, ctx, create_fields),
        ),
    )

    # CreateOrder with integrator attribution (non-empty L2TxAttributes).
    create_with_integrator = {
        **create_fields,
        "client_order_index": 124,
        "integrator_account_index": 723_813,
        "integrator_taker_fee": 250,
        "integrator_maker_fee": 100,
    }

    ctx = {**base_ctx, "nonce": 1}
    vectors.append(
        build_vector(
            "create_order",
            ctx,
            create_with_integrator,
            gen_create_order(lib, ctx, create_with_integrator),
        ),
    )

    # CancelOrder by client order index.
    cancel_fields = {
        "market_index": 0,
        "index": 123,
        "skip_nonce": 0,
    }

    ctx = {**base_ctx, "nonce": 2}
    vectors.append(
        build_vector(
            "cancel_order",
            ctx,
            cancel_fields,
            gen_cancel_order(lib, ctx, cancel_fields),
        ),
    )

    # ModifyOrder: bump size and price.
    modify_fields = {
        "market_index": 0,
        "index": 123,
        "base_amount": 1_100,
        "price": 410_000,
        "trigger_price": 0,
        "integrator_account_index": 0,
        "integrator_taker_fee": 0,
        "integrator_maker_fee": 0,
        "skip_nonce": 0,
    }

    ctx = {**base_ctx, "nonce": 3}
    vectors.append(
        build_vector(
            "modify_order",
            ctx,
            modify_fields,
            gen_modify_order(lib, ctx, modify_fields),
        ),
    )

    # ApproveIntegrator off the trading critical path.
    approve_fields = {
        "integrator_account_index": 723_813,
        "max_perps_taker_fee": 500,
        "max_perps_maker_fee": 200,
        "max_spot_taker_fee": 600,
        "max_spot_maker_fee": 300,
        "approval_expiry": 1_780_000_000_000,
        "skip_nonce": 0,
    }

    ctx = {**base_ctx, "nonce": 4}
    vectors.append(
        build_vector(
            "approve_integrator",
            ctx,
            approve_fields,
            gen_approve_integrator(lib, ctx, approve_fields),
        ),
    )

    # CreateOrder buy + reduce-only: covers is_ask=False and reduce_only=True
    # paths absent from the baseline vector.
    buy_reduce_only = {
        **create_fields,
        "client_order_index": 200,
        "is_ask": False,
        "reduce_only": True,
    }

    ctx = {**base_ctx, "nonce": 5}
    vectors.append(
        build_vector(
            "create_order",
            ctx,
            buy_reduce_only,
            gen_create_order(lib, ctx, buy_reduce_only),
        ),
    )

    # CancelOrder skip_nonce=1: exercises the attribute-aggregation branch on
    # the cancel hash and the {"4":1} JSON shape.
    cancel_skip_fields = {
        "market_index": 0,
        "index": 124,
        "skip_nonce": 1,
    }

    ctx = {**base_ctx, "nonce": 6}
    vectors.append(
        build_vector(
            "cancel_order",
            ctx,
            cancel_skip_fields,
            gen_cancel_order(lib, ctx, cancel_skip_fields),
        ),
    )

    # ApproveIntegrator skip_nonce=1: same gate, on the approve path.
    approve_skip = {
        **approve_fields,
        "skip_nonce": 1,
    }

    ctx = {**base_ctx, "nonce": 7}
    vectors.append(
        build_vector(
            "approve_integrator",
            ctx,
            approve_skip,
            gen_approve_integrator(lib, ctx, approve_skip),
        ),
    )

    # ModifyOrder with integrator attribution: exercises the aggregate hash
    # branch on modify (the baseline modify vector has all-zero integrator
    # slots, which short-circuits to the body digest).
    modify_with_integrator = {
        **modify_fields,
        "integrator_account_index": 723_813,
        "integrator_taker_fee": 250,
        "integrator_maker_fee": 100,
    }

    ctx = {**base_ctx, "nonce": 8}
    vectors.append(
        build_vector(
            "modify_order",
            ctx,
            modify_with_integrator,
            gen_modify_order(lib, ctx, modify_with_integrator),
        ),
    )

    # Conditional CreateOrder types 2-5. Market-trigger variants require IOC;
    # limit-trigger variants use GTT. Each carries a non-zero trigger price.
    conditional_orders = [
        {
            **create_fields,
            "client_order_index": 202,
            "price": 390_000,
            "order_type": 2,  # Stop loss
            "time_in_force": 0,
            "trigger_price": 395_000,
        },
        {
            **create_fields,
            "client_order_index": 203,
            "price": 390_000,
            "order_type": 3,  # Stop loss limit
            "time_in_force": 1,
            "trigger_price": 395_000,
        },
        {
            **create_fields,
            "client_order_index": 204,
            "price": 420_000,
            "is_ask": False,
            "order_type": 4,  # Take profit
            "time_in_force": 0,
            "trigger_price": 415_000,
        },
        {
            **create_fields,
            "client_order_index": 205,
            "price": 420_000,
            "is_ask": False,
            "order_type": 5,  # Take profit limit
            "time_in_force": 1,
            "trigger_price": 415_000,
        },
    ]

    for nonce, fields in enumerate(conditional_orders, start=9):
        ctx = {**base_ctx, "nonce": nonce}
        vectors.append(
            build_vector("create_order", ctx, fields, gen_create_order(lib, ctx, fields)),
        )

    # Account-wide immediate cancel. Market index 255 is the upstream nil
    # sentinel, so this covers the same account-wide payload Rust emits.
    cancel_all_fields = {
        "time_in_force": 0,
        "scheduled_time_ms": 0,
        "cancel_all_market_index": 255,
        "skip_nonce": 0,
    }

    ctx = {**base_ctx, "nonce": 13}
    vectors.append(
        build_vector(
            "cancel_all_orders",
            ctx,
            cancel_all_fields,
            gen_cancel_all_orders(lib, ctx, cancel_all_fields),
        ),
    )

    # UpdateLeverage: 5% initial margin (20x), isolated mode.
    update_leverage_fields = {
        "market_index": 3,
        "initial_margin_fraction": 500,
        "margin_mode": 1,
        "skip_nonce": 0,
    }

    ctx = {**base_ctx, "nonce": 14}
    vectors.append(
        build_vector(
            "update_leverage",
            ctx,
            update_leverage_fields,
            gen_update_leverage(lib, ctx, update_leverage_fields),
        ),
    )

    # Production integrator attribution uses the account index with zero fee
    # overrides. Keep create and modify vectors for this partial map shape.
    production_create = {
        **create_fields,
        "client_order_index": 206,
        "integrator_account_index": 723_813,
    }

    ctx = {**base_ctx, "nonce": 15}
    vectors.append(
        build_vector(
            "create_order",
            ctx,
            production_create,
            gen_create_order(lib, ctx, production_create),
        ),
    )

    production_modify = {
        **modify_fields,
        "index": 125,
        "integrator_account_index": 723_813,
    }

    ctx = {**base_ctx, "nonce": 16}
    vectors.append(
        build_vector(
            "modify_order",
            ctx,
            production_modify,
            gen_modify_order(lib, ctx, production_modify),
        ),
    )

    vectors.extend(_widened_tx_vectors(lib, base_ctx, create_fields, modify_fields))

    return vectors


def build_self_trade_vectors(lib: ctypes.CDLL, base_ctx: dict, create_fields: dict) -> list[dict]:
    """
    Generate every permitted self-trade attribute pair with zero integrator fees.
    """
    vectors: list[dict] = []

    for behavior in range(SELF_TRADE_BEHAVIOR_REDUCE + 1):
        for equality in range(SELF_TRADE_EQUALITY_MASTER_ACCOUNT_INDEX + 1):
            if (
                behavior == SELF_TRADE_BEHAVIOR_REDUCE
                and equality == SELF_TRADE_EQUALITY_MASTER_ACCOUNT_INDEX
            ):
                continue

            for integrator in (0, 723_813):
                fields = {
                    **create_fields,
                    "integrator_account_index": integrator,
                    "self_trade_behavior_mode": behavior,
                    "self_trade_equality_mode": equality,
                }

                ctx = {**base_ctx, "nonce": 50 + len(vectors)}
                vectors.append(
                    build_vector("create_order", ctx, fields, gen_create_order(lib, ctx, fields)),
                )

    return vectors


if __name__ == "__main__":
    raise SystemExit(main())
