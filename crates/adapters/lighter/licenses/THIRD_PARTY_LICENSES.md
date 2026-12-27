# Third-Party Licenses (Lighter adapter)

This crate references third-party material for the cryptographic primitives
and oracle fixtures Lighter requires for L2 transaction signing.

- **Thomas Pornin - `ecgfp5` reference Rust implementation**
  - Usage: The Rust implementation under `src/signing/field/` and
    `src/signing/curve/` is an original Rust implementation of the Goldilocks
    field `Fp = 2^64 - 2^32 + 1`, the quintic extension `GF(p^5)`, and the
    `ecgfp5` elliptic curve. It follows Pornin's published paper
    (*EcGFp5: a Specialized Elliptic Curve*, IACR ePrint 2022/274) and uses
    the author's reference Rust code as a reading reference. Any
    constants and test vectors copied from upstream are pinned to a specific
    upstream revision and reproduced under `test_data/` for equivalence
    verification. The reference crate itself is consumed only by the
    publish=false fuzz crate under `fuzz/pornin/` (zero transitive deps; commit-pinned
    via the `rev` field in `fuzz/pornin/Cargo.toml`) and is not part of the
    crates.io-publishable package graph. The
    `fuzz/pornin/fuzz_targets/fuzz_pornin_diff_*.rs` targets assert byte-equality of
    every public algebra operation against the reference.
  - Attribution: Copyright (c) 2022 Thomas Pornin.
  - License: MIT License.
  - Source: <https://github.com/pornin/ecgfp5>
  - Full text: `MIT-pornin-ecgfp5.txt`

- **`elliottech/poseidon_crypto` contributors**
  - Usage: The Rust implementation under `src/signing/hash/` and
    `src/signing/schnorr/` is an original Rust implementation of Poseidon2
    hashing and the Schnorr binding Lighter applies on top of `ecgfp5`. It is
    written from public specifications, with `poseidon_crypto` used as the
    behavioral reference for Lighter's specific parameter sets (round
    constants, MDS matrices). Test vectors reproduced verbatim under
    `test_data/signing_field_goldilocks_vectors.json`,
    `test_data/signing_field_quintic_vectors.json`,
    `test_data/signing_curve_ecgfp5_vectors.json`,
    `test_data/signing_hash_poseidon2_vectors.json`, and
    `test_data/signing_schnorr_vectors.json` record the pinned upstream
    revision in their metadata.
  - Pinned revision: `fbd3713966eeeb9496166db9b599d4a3bb7b9e2b` (committed
    2026-04-10).
  - Attribution: contributors to `elliottech/poseidon_crypto`.
  - License: Apache License 2.0.
  - Source: <https://github.com/elliottech/poseidon_crypto>
  - Full text: `Apache-2.0-poseidon-crypto.txt`

- **`elliottech/lighter-go` and `elliottech/lighter-python` contributors**
  - Usage: The fixtures contain synthetic outputs for byte-equivalence tests. The crate signs
    transactions natively and neither vendors nor links the compiled SDK signers.
    - `scripts/oracle-py/lighter/` generates transaction, grouped-order, and account cancellation
      fixtures under `test_data/` using the `lighter-go` v1.0.12 signer at revision
      `324c93b067f24ede24918f3ac10663605d5f11c3`. The account cancellation fixture is
      `test_data/signing_cancel_all_tx_oracle.json`.
    - The auth-token and self-trade fixtures come from the official Python SDK.
    - `test_data/signing_ecdsa_oracle.json` and `test_data/signing_order_attributes_oracle.json`
      use the `lighter-sdk` 1.3.2 signer. The source distribution has SHA-256
      `a3bfe1435b4bd2f929f3f3e7551361bae8713b4ada03e64e8ee2ba6be6963b0a`.
    - The Core address in `test_data/signing_ecdsa_oracle.json` comes from a `lighter-go` test at revision
      `b1223ce99731ece71137cfaa21c210a8f38e31f0`.
    - The credential and execution tests use the Core and Robinhood Chain addresses from
      `signer/ecdsa_key_manager_test.go` in `lighter-go` v1.0.17 at revision
      `b4939100eb9193381c6345f04fdbe5d17ac7803c` as expected values.
  - Attribution: contributors to `elliottech/lighter-go` and `elliottech/lighter-python`.
  - License: Apache License 2.0 for the public Go and Python SDK repositories.
  - Sources: <https://github.com/elliottech/lighter-go>,
    <https://github.com/elliottech/lighter-python>.
  - Full text: `Apache-2.0-poseidon-crypto.txt` (shared Apache-2.0 text).
