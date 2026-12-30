# Lighter Fuzz Targets

Coverage-guided fuzz targets for Lighter signing, wire decoding, report parsing, and numeric
conversion. Run them when the signing surface, wire models, or parsers change, especially before
relying on the adapter against a live venue.

The ordinary targets are binary targets of `nautilus-lighter` behind its `fuzz` feature. The
workspace pins `libfuzzer-sys`, and `nautilus-live` owns the shared libFuzzer integration. The
Pornin differential targets remain in the `publish = false` package under `pornin/` so the
published Lighter package does not depend on the git-pinned reference implementation.

## Setup

Start from the repository root:

```bash
cargo install cargo-binstall --version "$(bash scripts/cargo-tool-version.sh cargo-binstall)" --locked
make install-tools
rustup toolchain install nightly
```

`make install-tools` installs the `cargo-fuzz` version pinned in `.nautilus-engineering/tools.toml`.

## Adapter targets

| Target                    | What it stresses                                                                                               |
| ------------------------- | -------------------------------------------------------------------------------------------------------------- |
| `fuzz-verify`             | `PublicKey::verify` against arbitrary `(pk, msg, sig)` byte triples.                                           |
| `fuzz-point-decode`       | `Point::decode` panic-freedom and decode/encode/decode round trip.                                             |
| `fuzz-signature-codec`    | `Signature::from_le_bytes_reduce` canonicality and codec idempotence.                                          |
| `fuzz-hash-no-pad`        | `hash_n_to_m_no_pad` panic-freedom, output length, and determinism.                                            |
| `fuzz-auth-message`       | `hash_auth_message` panic-freedom over arbitrary UTF-8.                                                        |
| `fuzz-compute-tx-hash`    | `compute_tx_hash` over arbitrary `CreateOrderTxInfo` body fields.                                              |
| `fuzz-scalar-mul-ct-diff` | `scalar_mul_ct` vs `scalar_mul` differential on every `(scalar, base)` pair.                                   |
| `fuzz-ws-decode`          | `LighterWsFrame` streaming parsers and `LighterBinaryOptionMarketStatsFrame` JSON round trips.                 |
| `fuzz-rest-decode`        | REST decode, instrument discovery and registry, snapshots, trades, bars, funding, and orders.                  |
| `fuzz-exec-report`        | Order, fill, and perpetual/binary option position reports, plus balance, margin, and account-state conversion. |
| `fuzz-numeric-parse`      | Tick and decimal price/quantity bounds, funding-rate sign, and timestamp scaling round trips.                  |

Direct adapter-target runs disable the workspace's fat-LTO release setting because it is
incompatible with sanitizer-coverage linking. The shared runner sets this environment override
automatically.

Run one adapter target:

```bash
CARGO_PROFILE_RELEASE_LTO=false cargo +nightly fuzz run fuzz-verify \
  --fuzz-dir crates/adapters/lighter \
  --features fuzz
```

Run a bounded adapter target:

```bash
CARGO_PROFILE_RELEASE_LTO=false cargo +nightly fuzz run fuzz-verify \
  --fuzz-dir crates/adapters/lighter \
  --features fuzz \
  -- \
  -max_total_time=60
```

Grind all adapter targets with 5-minute slices, or select a subset by name:

```bash
scripts/fuzz-adapter.sh lighter
scripts/fuzz-adapter.sh lighter 600
scripts/fuzz-adapter.sh lighter 600 scalar
```

Corpora accumulate under `crates/adapters/lighter/corpus/<target>/`. Crash artifacts land under
`crates/adapters/lighter/artifacts/<target>/`.

## Seeds

The JSON targets (`fuzz-ws-decode`, `fuzz-rest-decode`, and `fuzz-exec-report`) benefit from
captured payloads in `crates/adapters/lighter/test_data/`. Pass the target corpus directory first
so libFuzzer writes new inputs there, and `test_data/` second as a read-only seed directory:

```bash
mkdir -p crates/adapters/lighter/corpus/fuzz-ws-decode
CARGO_PROFILE_RELEASE_LTO=false cargo +nightly fuzz run fuzz-ws-decode \
  crates/adapters/lighter/corpus/fuzz-ws-decode \
  crates/adapters/lighter/test_data \
  --fuzz-dir crates/adapters/lighter \
  --features fuzz \
  -- \
  -max_total_time=60
```

`fuzz-ws-decode`, `fuzz-rest-decode`, and `fuzz-exec-report` deserialize venue channels and symbols
into process-wide `Ustr` storage, so run long sessions in bounded, recycled worker slices (for
example via `scripts/fuzz-adapter.sh lighter` or `-max_total_time=...`). `fuzz-numeric-parse` and
the signing targets unpack bytes directly and need no JSON seeds.

## Pornin differential targets

| Target                        | What it stresses                                                       |
| ----------------------------- | ---------------------------------------------------------------------- |
| `fuzz_pornin_diff_decode`     | `Point::decode` vs Pornin's reference on every `Fp5`.                  |
| `fuzz_pornin_diff_scalar_mul` | `Point::scalar_mul` vs Pornin's reference on every `(s, base)` pair.   |
| `fuzz_pornin_diff_algebra`    | Field, scalar, and curve algebra vs Pornin's reference implementation. |

Run or grind the retained standalone targets:

```bash
cargo +nightly fuzz run fuzz_pornin_diff_decode \
  --fuzz-dir crates/adapters/lighter/fuzz/pornin
crates/adapters/lighter/fuzz/pornin/grind.sh
crates/adapters/lighter/fuzz/pornin/grind.sh 600 scalar
```

Their corpora and crash artifacts remain under `crates/adapters/lighter/fuzz/pornin/`.

## Adding a target

For an ordinary target:

1. Add a `.rs` file under `crates/adapters/lighter/fuzz/fuzz_targets/`.
2. Register it as a `[[bin]]` in `crates/adapters/lighter/Cargo.toml` with
   `required-features = ["fuzz"]`, `test = false`, `doc = false`, and `bench = false`.
3. Import `nautilus_live::fuzz::fuzz_target` and assert the deterministic invariants promised by
   the API.

Add a target under `fuzz/pornin/` only when it requires the git-pinned Pornin reference.
