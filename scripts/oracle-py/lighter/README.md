# Lighter signing tx oracle

Layer 2 fixture generator. Loads the compiled signer released by `lighter-go`,
runs it against fixed inputs for trading-critical L2 transaction types, and dumps the canonical `tx_info`,
`tx_hash`, and signature bytes as JSON. The fixture lands at
`crates/adapters/lighter/test_data/signing_tx_oracle.json` and is loaded by
`#[cfg(test)] mod tests` in `signing/tx/encode.rs` to assert byte-equivalence
with the official signer outputs. The optional grouped fixture covers native OTO, OCO, and OTOCO.

This is the "Layer 2" gate from the signing plan: open-source Go reference
behavior is verified by the field/curve/hash/Schnorr fixture vectors, and the
official compiled signer is checked here as an SDK oracle. Live round-trip
testing remains the final gate for what the venue's sequencer accepts.

The signature (`Sig`) is non-deterministic: the upstream signer draws a fresh
nonce `k` per call. The fixture pins the inputs and the resulting tx_hash for
deterministic byte-equality, plus the signature bytes for the verify-side
round trip.

## Upstream reference

- Reference: [lighter-go v1.0.12](https://github.com/elliottech/lighter-go/releases/tag/v1.0.12),
  revision `324c93b067f24ede24918f3ac10663605d5f11c3`.
- License: Apache-2.0 (Go repository; compiled signer distributed as a binary).

The transaction and grouped-order fixtures cover market IDs `40000`, `4294967296`, and
`281474976710655` across create, cancel, modify, grouped orders, and leverage updates.
The v1.0.12 signer's upper market-ID bound is `281474976710655` (`2^48 - 1`); larger IDs are excluded
because its validation rejects them. Order and leverage transactions also reject `255`; see the pinned
[market-ID bounds](https://github.com/elliottech/lighter-go/blob/324c93b067f24ede24918f3ac10663605d5f11c3/types/txtypes/constants.go#L170-L173).

This program is committed for reproducibility. It is not built into the crate
and is run by hand whenever the upstream signer is bumped or new tx types are
added.

## How to run

```bash
curl -fL https://github.com/elliottech/lighter-go/releases/download/v1.0.12/lighter-signer-linux-amd64.so \
    -o /tmp/lighter-signer-linux-amd64.so
cd scripts/oracle-py/lighter
python3 generate_oracle.py \
    --signer /tmp/lighter-signer-linux-amd64.so \
    --out ../../../crates/adapters/lighter/test_data/signing_tx_oracle.json \
    --grouped-out ../../../crates/adapters/lighter/test_data/signing_grouped_tx_oracle.json
```

The revision above identifies the release tag. The Linux AMD64 release asset used for these fixtures
has SHA-256 `7f107a0e2240aa40c9f0ae8aba396380fe62892fe199dd3691e3103fc9a6fd8e`.

`--grouped-out` optionally writes the grouped fixture to the supplied path, covering OTO, OCO, and
OTOCO with empty and populated transaction attributes. For the script's output flags, use the signer
at the pinned `UPSTREAM_REVISION` in `generate_oracle.py`. Regenerate the auth-token, self-trade, and
account cancellation fixtures with their optional flags.

`--self-trade-out` optionally writes every permitted self-trade behavior/equality pair, with and
without zero-fee integrator attribution. Default-valued modes do not contribute to the attribute hash.

`--cancel-all-out ../../../crates/adapters/lighter/test_data/signing_cancel_all_tx_oracle.json`
writes immediate, scheduled, and abort-scheduled account-wide cancellation vectors. Each mode uses
the nil market sentinel `255`, so no market-scoping attribute enters the signed payload.

`--auth-out` is optional. When set, the script also drives the signer's
`CreateAuthToken` against fixed `(deadline, account_index, api_key_index)`
triples and writes the signed REST/WS auth tokens to the named JSON file.
The Rust side loads it from `signing/auth_token.rs` to verify oracle tokens
against the same recomputed digest.

Download the release asset for your platform; on Apple Silicon macOS use
`lighter-signer-darwin-arm64.dylib`. The script uses a fixed private key and records the
signer's wall-clock `ExpiredAt`. Regeneration changes expiry, hashes, and random signatures;
the committed fixtures provide fixed inputs for deterministic Rust comparisons.

## Vector shape

Each entry has the form:

```json
{
  "kind":          "create_order",
  "chain_id":      300,
  "sk":            "<hex 40 bytes>",
  "account_index": 12345,
  "api_key_index": 5,
  "expired_at":    1777804107504,
  "nonce":         42,
  "fields":        {"market_index": 0, "...": "..."},
  "tx_type":       14,
  "tx_info":       "<json string emitted by the signer>",
  "tx_hash":       "<hex 40 bytes; the signed message hash>",
  "sig":           "<hex 80 bytes; s_le || e_le>"
}
```

The Rust tests assert:

- `tx_hash` byte-equality vs what our `signing/tx/encode.rs` produces from the
  same fields. Hash assembly is deterministic.
- `pk.verify(tx_hash, sig)` accepts the upstream signature, gating that our
  field/curve/hash/Schnorr decoder agrees with what the compiled signer emits.
- A round trip: signing the same hash under the same `sk` with our explicit-`k`
  variant produces a sig that our `verify` accepts. The signer's `Sig` and
  ours will not be byte-equal because `k` is sampled fresh, but both are
  valid signatures of the same hash.

## Regenerate the ECDSA fixture

`crates/adapters/lighter/test_data/signing_ecdsa_oracle.json` records the cancel-order transaction
and auth token from the compiled signer in the [`lighter-sdk` 1.3.2 source distribution](https://pypi.org/project/lighter-sdk/1.3.2/#files).
Verify the archive SHA-256 against the [adapter's license notes](../../../crates/adapters/lighter/licenses/THIRD_PARTY_LICENSES.md).
Extract the shared library for your platform from `lighter_sdk-1.3.2/lighter/signers/`.

From the repository root, pass the extracted signer to this command. The synthetic key matches the
[pinned upstream address test](https://github.com/elliottech/lighter-go/blob/b1223ce99731ece71137cfaa21c210a8f38e31f0/signer/ecdsa_key_manager_test.go).

```bash
python3 -B - /path/to/lighter-signer-linux-amd64.so > /tmp/signing_ecdsa_oracle.json <<'PY'
import json
from pathlib import Path
import sys

sys.path.insert(0, "scripts/oracle-py/lighter")
from generate_oracle import gen_auth_token, gen_cancel_order, setup_lib, take_str

signer = setup_lib(Path(sys.argv[1]))
chain_id, account, slot = 304, 12345, 5
synthetic_key = f"{1:064x}".encode("ascii")
if error := take_str(signer, signer.CreateClient(b"", synthetic_key, chain_id, slot, account)):
    raise SystemExit(error)

cancel = gen_cancel_order(
    signer,
    {"nonce": 41, "api_key_index": slot, "account_index": account},
    {"market_index": 3, "index": 129678, "skip_nonce": 0},
)
print(json.dumps({
    "chain_id": chain_id,
    "auth_token": gen_auth_token(signer, 1800000000, slot, account),
    "tx_type": cancel["tx_type"],
    "tx_hash": cancel["tx_hash"],
    "tx_info": cancel["tx_info_decoded"],
    "address": "0xc7cddbf948d1f78144306ac73f197482fe035c2a",
}, indent=2))
PY
```

The signer sets `ExpiredAt` from its clock, so a fresh cancel-order fixture has a new expiry, hash,
and signature. The fixed-deadline auth token and address remain reproducible.

## Regenerate the order attributes fixture

Use the same verified `lighter-sdk` 1.3.2 signer as the ECDSA fixture. From the repository root,
replace the signer path and run the command below to generate the versioned modification and
market-filtered cancellation vectors.

```bash
oracle_path=$(mktemp)
if python3 -B - /path/to/lighter-signer-linux-amd64.so > "$oracle_path" <<'PY'
import json
from pathlib import Path
import sys

sys.path.insert(0, "scripts/oracle-py/lighter")
from generate_oracle import build_order_attributes_vectors, fixed_private_key, setup_lib, take_str

signer = setup_lib(Path(sys.argv[1]))
ctx = {
    "chain_id": 300,
    "account_index": 12345,
    "api_key_index": 5,
    "private_key": fixed_private_key(),
}
if error := take_str(signer, signer.CreateClient(
    b"", ctx["private_key"].encode("ascii"), ctx["chain_id"],
    ctx["api_key_index"], ctx["account_index"],
)):
    raise SystemExit(error)

print(json.dumps({
    "metadata": {
        "source": "lighter-sdk 1.3.2 source distribution",
        "sha256": "a3bfe1435b4bd2f929f3f3e7551361bae8713b4ada03e64e8ee2ba6be6963b0a",
        "license": "Apache-2.0 (lighter-go and lighter-python)",
    },
    "vectors": build_order_attributes_vectors(signer, ctx),
}, indent=2))
PY
then
    mv "$oracle_path" crates/adapters/lighter/test_data/signing_order_attributes_oracle.json
else
    rm "$oracle_path"
    false
fi
```
