# Backtest Engine Benchmarks

This document records the native canonical benchmark, its dated optimization decisions, the
v1.231.0 and v2 comparison, account-history retention measurements, HEDGING position-update
measurements, and the benchmark's CI role.
Use the native sections to reproduce a workload or evaluate an optimization under equivalent controls.
Use the version comparison to inspect the released Cython and Rust/PyO3 results and their raw evidence.

The November 29 changes reduced preloaded replay time by 28.13% with legacy inputs and 27.07% with typed inputs.
The full legacy workload, including data loading and setup, took 21.47% less time.
See the [idle matching, L1 cache, and batch registration measurements](#2026-11-29-idle-matching-l1-order-cache-and-batch-registration).

## Native canonical benchmark

### Workload

The matrix loads the first 10,000 rows of the checked-in
`test_data/btc-perp-20211231-20220201_1m.csv` file. It normalizes prices and volumes to the
instrument precision, then derives a zero-spread quote from each raw close so `LAST` bars and
market orders share one deterministic recorded price stream. Every scenario processes the same
10,000 quotes and 10,000 one-minute bars with bypass logging, analysis disabled, default optional
services, and one simulated venue.

| Scenario                | Submitted | Rejected | Filled | Canceled | Positions | Accounts |
| ----------------------- | --------: | -------: | -----: | -------: | --------: | -------: |
| Replay only             |         0 |        0 |      0 |        0 |         0 |        1 |
| Scheduled market orders |        64 |        0 |     64 |        0 |        32 |        1 |
| Passive limit orders    |        64 |        0 |      0 |       64 |         0 |        1 |
| Bar EMA cross           |       450 |        0 |    450 |        0 |       225 |        1 |

Each scenario runs under two input modes. The legacy mode submits one interleaved `Vec<Data>`
through `BacktestEngine::add_data`. The typed mode submits the same rows as a quote batch followed
by a bar batch through `BacktestEngine::add_data_batch`, so equal-timestamp order matches the legacy
stream. Typed cases append `_typed` to the scenario name, such as `replay_only_typed`; legacy cases
keep the bare scenario name so earlier baselines stay comparable. The correctness test requires both
modes to produce identical canonical results.

Before timing, the benchmark compares each result with its checked-in reference: an exact
trading-state fingerprint and numerical values. The fingerprint contains these counts, all 20,000
processed data events, execution event counts, the account digest, and a state digest.
The [canonical comparison rules](../../../docs/developer_guide/benchmarking.md#canonical-backtest-workloads)
define the numerical fields and tolerances.
The correctness test also requires the preloaded and freshly loaded paths to produce identical
canonical results. Both precision modes produce the same trading-state fingerprint, but some
numerical values differ beyond the tolerances, so each mode has its own reference files.
This check excludes the full `CanonicalBacktestResult` digest, which preserves exact `f64` bits.

### Absolute baseline environment

| Item                 | Value                                                                      |
| -------------------- | -------------------------------------------------------------------------- |
| CPU                  | AMD Ryzen Threadripper 9980X, 64 cores, 128 threads                        |
| OS                   | Ubuntu 24.04.4 LTS, `x86_64`                                               |
| Kernel               | Linux 7.0.0-28-generic                                                     |
| Repository revision  | `31b04e2886369c8951872f84b5ad6169953b19aa`                                 |
| Measured source tree | `7817e1e15122ecb6e749c33b8d6d093696cb96c6`                                 |
| Benchmark executable | SHA-256 `e28182146a5d344391894b6eac90efc5fa7effb370fa6d2025b8f3025ff9fa7d` |
| Rust                 | `rustc 1.97.1`, LLVM 22.1.6                                                |
| Cargo                | `cargo 1.97.1`                                                             |
| Cargo features       | Crate default feature set (empty); standard precision                      |
| Profile              | `bench-lto`: release, fat LTO, one codegen unit, full debug information    |

The measured source tree contains staged changes on top of the repository revision above. Changes
made after the measurement add feature-specific result expectations outside the returned timing;
they do not alter the standard-precision fixture, engine configuration, actions, or `run()` path.

### Measurement controls

- CPU governor: observed `powersave`; no host state was changed.
- Governor policy: the repository recommends `performance` for published numbers. Because this
  baseline used `powersave`, compare it only with runs under the same governor. Repeat the matrix
  under `performance` before using it as a release or pull-request headline baseline.
- ASLR: disabled per benchmark process with `setarch "$(uname -m)" -R`.
- CPU scheduling: SMT and boost enabled; the benchmark thread was not pinned.
- Machine state: benchmark runs started after other Rust builds on the host completed.
- Warm-up: 3 seconds per case before each measurement.
- Sampling: 50 samples over a 5-second target measurement period per case.
- Run order: each round alternated `run_preloaded` and `load_build_run` for replay, scheduled
  market orders, passive limit orders, and bar EMA cross. The second and third rounds rotated the
  scenario order.
- Aggregation: median of three point estimates. Spread is `(maximum - minimum) / median`; the noise
  band is the observed minimum to maximum range for that row.

Before changing production code, establish a fresh noise spread for the selected timed boundary.
Normalize its profiled cost to that boundary, then estimate the share the candidate can realistically
remove. Stop after profiling when that conservative estimate is at or below the spread. When it is
only marginally above, reduce noise or choose a larger target before implementing the candidate.
Reconsider a rejected candidate only after a material implementation, dependency, toolchain, or
representative-workload change, or after reducing the noise spread enough to resolve its prior result.

### Reproduce the matrix

```bash
CARGO_BUILD_JOBS=16 cargo build --locked -p nautilus-backtest \
    --profile bench-lto --bench engine

for round in \
    "canonical_1:passive_limit_orders bar_ema_cross replay_only scheduled_market_orders" \
    "canonical_2:scheduled_market_orders replay_only bar_ema_cross passive_limit_orders" \
    "canonical_3:replay_only scheduled_market_orders passive_limit_orders bar_ema_cross"
do
    baseline=${round%%:*}
    scenarios=${round#*:}
    for scenario in $scenarios; do
        CARGO_BUILD_JOBS=16 setarch "$(uname -m)" -R \
            cargo bench --locked -p nautilus-backtest --profile bench-lto \
            --bench engine -- "^backtest_engine/canonical/.*/${scenario}$" \
            --warm-up-time 3 --measurement-time 5 --sample-size 50 \
            --save-baseline "$baseline" --noplot --quiet
    done
done
```

Criterion's `median.point_estimate` from each named baseline supplies the three per-row values.
The typed cases use the same commands with `_typed` appended to each scenario name.

For policy and the general noise-reduction recipe, see
[`BENCHMARKING.md`](../../../BENCHMARKING.md) at the repository root.

### 2026-08-10 absolute baseline

Lower is better. Each case processes 20,000 data events.

The table reports the median of three interleaved runs on the same host. Refresh the full matrix
after a substantive backtest-engine change or dependency upgrade. Focused comparisons do not
replace it. Absolute values vary by machine; treat a result inside its recorded noise band as
equivalent. This matrix predates the 2026-08-29 L1 replacement, which remeasured the replay-only
preloaded case.

| Scenario                | Preloaded `run()` median | Noise band, spread      | Full load/setup/run median | Noise band, spread      |
| ----------------------- | -----------------------: | ----------------------- | -------------------------: | ----------------------- |
| Replay only             |                23.285 ms | 22.398-23.641 ms, 5.3%  |                  30.141 ms | 30.136-30.289 ms, 0.5%  |
| Scheduled market orders |                25.920 ms | 25.377-28.271 ms, 11.2% |                  32.946 ms | 32.073-36.032 ms, 12.0% |
| Passive limit orders    |                39.318 ms | 38.887-43.839 ms, 12.6% |                  46.627 ms | 45.375-46.839 ms, 3.1%  |
| Bar EMA cross           |                37.326 ms | 37.103-41.650 ms, 12.2% |                  44.734 ms | 42.925-44.753 ms, 4.1%  |

### Initial profile

The host's `perf_event_paranoid=4` blocked `cargo flamegraph`; no kernel setting or privilege
changed. GNU `gprofng` 2.42 supplied unprivileged one-millisecond clock sampling. The original
collection used this command, with the measured executable identified by its SHA-256 above:

```bash
setarch "$(uname -m)" -R gprofng collect app -p 1 -t 25s -F off \
    -a usedldobjects -O /tmp/nautilus-backtest-bar-ema.er \
    target/bench-lto/deps/engine-9b29539648f11cbf \
    --bench --profile-time 15 \
    '^backtest_engine/canonical/run_preloaded/bar_ema_cross$'

gprofng display text -functions /tmp/nautilus-backtest-bar-ema.er
```

The executable name contains a Cargo-generated artifact hash. After rebuilding, substitute the new
`engine-*` path, set `TEST_DATA_ROOT_PATH` to the absolute repository root, and use a new output directory.

The profile captured 13.502 seconds of CPU samples. Criterion's profile mode observes benchmark
setup and post-run fingerprint checks even though `iter_custom` excludes them from the reported
median. `BacktestEngine::run` accounted for 3.098 seconds inclusive, so 10.404 seconds, or 77.1%,
of the captured samples fell outside the timed region. Within the `run` stack, the largest visible
descendant was `OrderMatchingEngine::process_trade_ticks_from_bar` at 1.858 seconds inclusive.
`OrderBook::update_trade_tick` accounted for 1.244 seconds inclusive within that path.

The profile promoted the bar-execution trade-tick path for investigation, starting with the
order-book updates beneath `process_trade_ticks_from_bar`. Each fixture row also supplies a quote
at the same recorded close, so this target applies to the mixed quote-and-bar workload rather than
an isolated bar path. The profile alone did not justify a code change. The 2026-08-10 baseline
includes no production optimization.

## Optimization record

The 2026-08-29 and 2026-08-30 campaigns used profiles to select targets and elapsed-time
comparisons to make adoption decisions. Unless a campaign states otherwise, its comparison used
the Threadripper 9980X host above with Ubuntu 24.04.4 LTS and Linux 7.0.0-28-generic. All 128 logical
CPU governors remained `powersave`; ASLR was disabled per process, and the benchmark thread was not
pinned. No campaign changed a host control. Rust and Cargo 1.98.0 with LLVM 22.1.8 built each
measured executable once for reuse with standard precision, the default empty `nautilus-backtest`
feature set, and `bench-lto`. Campaigns that copied executables to immutable paths record their
SHA-256 and ELF build IDs below.

Each candidate comparison established a fresh baseline spread before candidate timing, alternated
baseline and candidate executables, and checked the exact canonical fingerprints. The campaign
section records stricter host-load acceptance rules, different sampling controls, or any missing
artifact identity. A profile share selects a target; it never establishes an elapsed-time change.

| Date       | Target or protocol                      | Fresh decision threshold | Result                                 | Decision               |
| ---------- | --------------------------------------- | -----------------------: | -------------------------------------- | ---------------------- |
| 2026-08-29 | Redundant L1 deletion                   |                  0.6843% | 20.32% median reduction                | Retained               |
| 2026-08-29 | L1 level and order-map allocation reuse |                    1.56% | 7.42% median reduction                 | Retained               |
| 2026-08-29 | Same-price L1 B-tree node reuse         |             7.178740975% | All pairs within the baseline spread   | Rejected               |
| 2026-08-29 | Trade ID stack formatting               |             4.478442932% | 16.351% median reduction               | Retained               |
| 2026-08-30 | Same-ID L1 order-map value replacement  |             5.266290514% | 5.004521922% median reduction          | Rejected               |
| 2026-08-30 | Empty command-queue fast path           |             6.326209262% | 4.712818562% estimated removable share | Not implemented        |
| 2026-08-30 | Shared-host measurement controls        |     50% spread reduction | Neither candidate protocol qualified   | Existing controls kept |
| 2026-08-30 | Pending queue snapshot                  |                   3.790% | 10.302% median reduction               | Retained               |
| 2026-08-30 | Current-HEAD target search              |            10.872622191% | No eligible target                     | No candidate           |
| 2026-09-04 | Typed batch input                       |    Per-row baseline band | Typed within legacy round bands        | Retained               |
| 2026-11-02 | L1 cache map ahash swap                 |             3.241947562% | 4.27% median regression                | Rejected               |
| 2026-11-02 | Empty command-queue fast path           |            13.510776671% | 0.932517798% estimated removable share | Not implemented        |
| 2026-11-28 | L1, depth, and queue-position updates   |   Disjoint session bands | 18.08% less preloaded replay time      | Retained               |
| 2026-11-29 | Idle matching, L1 cache, and data setup |   Disjoint session bands | 28.13% less preloaded replay time      | Retained               |
| 2026-12-02 | Synthetic bar trade IDs                 |   Disjoint session bands | 9.63% less preloaded replay time       | Retained               |
| 2026-12-16 | Typed message dispatch                  |   Disjoint primary bands | 7.16% less preloaded replay time       | Retained               |
| 2026-12-16 | Replay cursor lookup                    |       1.36% typed spread | 3.07% more typed replay time           | Rejected               |
| 2026-12-16 | L2 depth level reuse                    |    0.84% L2 delta spread | 2.21% more L2 delta replay time        | Rejected               |
| 2026-12-16 | Simulated L1 queue updates              |      1.25% replay spread | 4.66% more high-precision replay time  | Rejected               |
| 2026-12-21 | Replay timestamp reuse                  |    95% CIs, <5% slowdown | No clear preloaded gain                | Rejected               |
| 2026-12-21 | L1 book level replacement               |        Fresh-copy 95% CI | 12.21% less preloaded replay time      | Retained               |
| 2026-12-23 | In-place replay heap update             |    95% CIs, <5% slowdown | No clear preloaded typed replay gain   | Rejected               |
| 2026-12-23 | Matching engine cleanup                 |    95% CIs, <5% slowdown | 5.97% less preloaded passive time      | Retained               |
| 2026-12-28 | Simulated L1 queue updates              |    95% CIs, <5% slowdown | 2.92% less typed passive run time      | Retained               |
| 2027-01-02 | L2 depth level reuse                    |    95% CIs, <5% slowdown | 45.47% less 10-level refresh time      | Retained               |
| 2027-01-02 | First-order replacement without hashing |    95% CIs, <5% slowdown | 15.17% less Deribit L2 replay time     | Retained               |

### 2026-08-29: L1 replacement

This campaign profiled all four canonical scenarios under both exact benchmark boundaries. As
percentages of total captured CPU samples, inclusive time for
`process_trade_ticks_from_bar` ranged from 13.67% to 47.12%, and inclusive time for
`OrderBook::update_trade_tick` ranged from 7.78% to 29.75%. `OrderBook::update_book_bid` and
`update_book_ask` removed the current top order immediately before `BookLadder::add(order, 0)`
cleared the ladder and inserted the replacement.

The candidate removed that redundant deletion. The baseline was the signed commit
`Optimize BacktestEngine inactive service paths`. Three paired sessions alternated immutable
baseline and candidate executables for canonical replay-only `run_preloaded`. Each run used a
3-second warm-up, a 5-second measurement target, and 50 samples.

| Pair order         | Baseline median | Candidate median | Reduction |
| ------------------ | --------------: | ---------------: | --------: |
| Baseline/candidate |       23.548 ms |        18.823 ms |    20.07% |
| Candidate/baseline |       23.053 ms |        17.790 ms |    22.83% |
| Baseline/candidate |       23.219 ms |        18.501 ms |    20.32% |

The median reduction was 20.32%. A fresh three-run pre-edit replay-only session established the
0.6843% observed noise spread, which every comparison pair cleared. The canonical correctness test
matched every exact result fingerprint for all four scenarios under both boundaries after the
change. The remaining seven canonical cases were fingerprint-verified but not re-timed.

### 2026-08-29: L1 level reuse

The baseline was the signed `Optimize OrderBook L1 replacement` commit. Fresh one-millisecond
`gprofng` profiles covered all four scenarios under both benchmark boundaries. As percentages of
total captured CPU samples, inclusive samples for `BookLadder::add` remained material in every case:

| Scenario                | Full load/setup/run | Preloaded `run()` |
| ----------------------- | ------------------: | ----------------: |
| Replay only             |              31.49% |            38.19% |
| Scheduled market orders |              23.09% |            26.41% |
| Passive limit orders    |              19.97% |            22.47% |
| Bar EMA cross           |              10.14% |             9.81% |

In replay only, sampled ladder work came from `OrderBook::update_trade_tick` under
`process_trade_ticks_from_bar` and from `OrderBook::update_quote_tick`. Both called
`BookLadder::add`. The same profile ranked allocation and `IndexMap` insertion among its largest
entries. Profile mode included setup and fingerprint work, so these percentages selected the
target but do not support the elapsed-time claim.

The candidate reuses the existing L1 `BookLevel` and its order-map allocation for internal quote
and trade tick replacement. It still clears every other level, the order cache, and incomplete
batch state before inserting the replacement. Zero-size updates still clear the side, and the
replacement remains available to later cache-backed updates and deletes.

| Item                 | Baseline                                                           | Candidate                                                          |
| -------------------- | ------------------------------------------------------------------ | ------------------------------------------------------------------ |
| Repository revision  | `ca823f818faa7535c1d147c5ce93e6031e2a997c`                         | Baseline revision plus the measured patch                          |
| Measured source tree | `3a5e146fb179836395b46cbb92944415d8bbc811`                         | `df8a9729980e701905293515ed992521662b2ea7`                         |
| Executable SHA-256   | `8c26d4b18dfe6743f095714f30b4a826f1de29c7bb8a7983ffc1ceb72bd9706d` | `22fc1721f71e6bf8b6c4b823ad8722b7b4e89c3b7350d86a2c109ac738a7abbb` |
| ELF build ID         | `0b1066eccb0b8ff5a287c200527a097e13783b7f`                         | `af4947418d7bbde1c1ef9535ab68f9e4e8be6a84`                         |

Later test and documentation additions do not alter the library source compiled into the measured
candidate executable. The paired run found no concurrent Rust build and recorded 95% to 99% CPU
idle in its host samples.

Three sessions alternated the immutable executables for canonical replay-only `run_preloaded`.
Each run used a 3-second warm-up, a 5-second measurement target, and 50 samples.

| Pair order         | Baseline median | Candidate median | Reduction |
| ------------------ | --------------: | ---------------: | --------: |
| Baseline/candidate |       19.784 ms |        18.162 ms |     8.20% |
| Candidate/baseline |       19.214 ms |        17.804 ms |     7.34% |
| Baseline/candidate |       19.333 ms |        17.897 ms |     7.42% |

The median reduction was 7.42%. Three pre-edit baseline sessions measured 19.533, 19.552, and
19.838 ms, for a 1.56% spread; every comparison pair cleared that threshold. This spread describes
repeatability within this session, so absolute medians are not comparable with earlier follow-ups.
The canonical correctness test matched every exact result fingerprint for all four scenarios under
both boundaries before and after the production change. Focused quote-tick tests cover positive
replacement, incomplete-batch reset, zero-size clearing, and deletion after replacement. The other
seven canonical cases were fingerprint-verified but not re-timed.

### 2026-08-29: Rejected same-price L1 node reuse

The baseline was the signed `Optimize OrderBook L1 level reuse` commit
`f87112bd2e356ce621fe4b09bfd329c70adf6735`. Fresh one-millisecond `gprofng` profiles covered all
four canonical scenarios under both boundaries. Inclusive samples for
`BookLadder::replace_l1` ranged from 8.94% to 35.74% of total captured CPU samples. Its B-tree
insertion ranged from 3.00% to 13.27%, and removing the current node ranged from 1.34% to 5.09%.

The candidate kept the sole existing `BookLevel` in the B-tree when its `BookPrice` matched the
replacement, then replaced its orders and reset the order cache and incomplete batch state in
place. Empty ladders, changed prices, and multiple existing levels continued through the prior
remove, clear, and reinsert path.

| Item                 | Baseline                                                           | Candidate                                                          |
| -------------------- | ------------------------------------------------------------------ | ------------------------------------------------------------------ |
| Repository revision  | `f87112bd2e356ce621fe4b09bfd329c70adf6735`                         | Baseline revision plus the measured patch                          |
| Measured source tree | `a069f478ef0315c385ef0fe45e3ea532703562de`                         | `39d7fdd7a3f8eb695d62b09308c4d82fe531ec4e`                         |
| Executable SHA-256   | `4c949cc095beae17d7047084bf8df588d06af438fbe4c8c9fc765f61ff52f9b6` | `b898927bb34d0ed0c0a584f78d8f627dd4ca6d72580841d2dbaf3be2806d06ed` |
| ELF build ID         | `15677b977ae773c38763608ec3fd4c2f30629f6e`                         | `bea9f4f9f30208c5d4edcbffc965548800a573d4`                         |

Accepted sessions recorded no concurrent Cargo work and 95% to 98% CPU idle. Runs with concurrent
Cargo work or CPU idle below the predeclared 95% floor were discarded.

Canonical replay-only `run_preloaded` was selected before viewing timing results because it had the
largest `BookLadder::replace_l1` inclusive share at 35.74% and excluded setup from the returned
duration. Three fresh baseline sessions measured 16.492150083, 17.152273000, and 17.723467333 ms.
Their 17.152273000 ms median and 7.178740975% full spread set the predeclared threshold. Three paired
sessions then alternated the immutable executables with a 3-second warm-up, a 5-second measurement
target, 50 samples, and isolated Criterion homes.

| Pair order         | Baseline median | Candidate median |     Reduction |
| ------------------ | --------------: | ---------------: | ------------: |
| Baseline/candidate | 18.788075900 ms |  18.277741900 ms |  2.716265373% |
| Candidate/baseline | 18.306483200 ms |  18.615707100 ms | -1.689149667% |
| Baseline/candidate | 18.577500800 ms |  17.914931000 ms |  3.566517408% |

The three reductions remained inside the 7.178740975% baseline spread, including one regression, so
the result is no measurable change. The correctness matrix matched all eight exact canonical
fingerprints. The measured candidate was removed. Its direct B-tree lookup could also panic for an
opposite-side replacement. A corrected equality-gated variant passed focused correctness checks but
was not timed, so it did not change the rejection.

Do not select this same-price in-map replacement again solely because `BookLadder::replace_l1` or
its B-tree operations remain prominent in a profile. Reconsider it only after a material
implementation, standard-library, toolchain, or representative-workload change, or after reducing
baseline spread enough to resolve the observed range. A different measured cost within
`BookLadder::replace_l1` remains eligible for investigation.

### 2026-08-29: Trade ID formatting

The baseline was the signed `Document OrderBook L1 optimization rejection` commit
`30dbec8ea3b10796c333247d5214e3886758e53f`. Fresh one-millisecond `gprofng` profiles covered all
four canonical scenarios under both benchmark boundaries. As percentages of total captured CPU
samples, inclusive samples for
`IdsGenerator::generate_trade_id` and for the allocation-backed formatting entry point were:

| Scenario                | Full load/setup/run ID generation | Full load/setup/run formatting | Preloaded `run()` ID generation | Preloaded `run()` formatting |
| ----------------------- | --------------------------------: | -----------------------------: | ------------------------------: | ---------------------------: |
| Replay only             |                            13.07% |                          9.87% |                          14.52% |                        8.94% |
| Scheduled market orders |                            10.55% |                          8.48% |                          12.37% |                        8.37% |
| Passive limit orders    |                             8.19% |                          6.57% |                           8.44% |                        5.89% |
| Bar EMA cross           |                             4.07% |                          4.49% |                           4.48% |                        4.05% |

The formatting percentages are the inclusive share for `alloc::fmt::format::format_inner`.
Profile mode included setup and fingerprint work, so these shares selected the target but do not
support the elapsed-time claim.

The candidate replaces the `format!` call in `IdsGenerator::generate_trade_id` with a stack buffer.
It writes the fixed-width lowercase hexadecimal hash and the zero-padded decimal execution counter
directly, then passes the resulting string slice through the same `TradeId::from` validation. The
counter still increments before hashing and formatting. Checked counter overflow, unchecked
wrapping, minimum three-digit padding, digit growth, and the 36-character limit retain their prior
behavior.

| Item                 | Baseline                                                           | Candidate                                                          |
| -------------------- | ------------------------------------------------------------------ | ------------------------------------------------------------------ |
| Repository revision  | `30dbec8ea3b10796c333247d5214e3886758e53f`                         | Baseline revision plus the measured patch                          |
| Measured source tree | `86007d5fb76ff719cbfb63b0a54697baeb107b10`                         | `6ded9b806f789d83e8e74a2fb315d02beedeaf24`                         |
| Executable SHA-256   | `e96730816eb9c6f3c57c98b06acad2da9cea76989cf084794f257da39e86c4bb` | `acbfd21e0acec786e808f487e8f37f23a7157f1702f33760441783068671f4b1` |
| ELF build ID         | `4e634bb099808fb65fd385bc0ef9d860d7872b6a`                         | `28332a01915deb7ad09a6e51148853e98aac859e`                         |

Three fresh baseline sessions measured 16.147417250, 16.537059000, and 16.888020000 ms. Their
16.537059000 ms median and 4.478442932% full spread set the predeclared threshold.
Canonical replay-only `run_preloaded` was selected before viewing candidate timing because it had
the largest `IdsGenerator::generate_trade_id` inclusive share at 14.52% and excluded setup from the
returned duration.

Three paired sessions alternated the immutable executables. Each run used an isolated Criterion
home, a 3-second warm-up, a 5-second measurement target, and 50 samples. Accepted sessions recorded
no concurrent Cargo, Rust compiler, Clippy, or Make work and 98.21% to 98.35% CPU idle. Sessions
where a sibling build appeared or CPU idle fell below the predeclared 95% floor were discarded.

| Pair order         | Baseline median | Candidate median | Reduction |
| ------------------ | --------------: | ---------------: | --------: |
| Baseline/candidate |    15.917690 ms |     13.617237 ms |   14.452% |
| Candidate/baseline |    16.763418 ms |     13.247239 ms |   20.975% |
| Baseline/candidate |    15.990977 ms |     13.376372 ms |   16.351% |

The median reduction was 16.351%, and every pair cleared the baseline spread threshold. The
optimization was retained. The immutable baseline and candidate executables matched all eight exact
canonical fingerprints. The canonical workload matrix test passed after the change. Focused trade
ID tests cover exact hash width and case, counter padding boundaries, the maximum valid length,
oversized values, counter mutation before validation, checked and unchecked overflow behavior,
reset behavior, and the existing Rust parity fixtures. All 31 tests in the `ids_generator` module
passed, along with focused rustfmt and Clippy checks. The later test strengthening and this benchmark
documentation do not alter the library code compiled into the measured candidate executable.

### 2026-08-30: Rejected L1 order-map value replacement

The baseline was the signed `Optimize IdsGenerator trade ID formatting` commit
`e67a439364f5ea2c08e836e85507374ceeb31157`. Fresh one-millisecond `gprofng` profiles covered all
four canonical scenarios under both benchmark boundaries. As percentages of total captured CPU
samples, inclusive samples for `IndexMap<u64, BookOrder>::insert_full` under
`BookLadder::replace_l1` were:

| Scenario                | Full load/setup/run | Preloaded `run()` |
| ----------------------- | ------------------: | ----------------: |
| Replay only             |               3.71% |             5.29% |
| Scheduled market orders |               3.06% |             3.66% |
| Passive limit orders    |               2.72% |             3.24% |
| Bar EMA cross           |               1.38% |             1.21% |

The insertion appeared beneath `BookLadder::replace_l1` in the call tree for the canonical quote-
and trade-tick paths. Profile mode included setup and fingerprint work, so these shares selected the
target but do not support the elapsed-time comparison. The candidate directly replaced the sole
stored order value when its ID matched the replacement ID, preserving the existing key and FIFO
slot. Different IDs and multi-order levels retained the prior clear-and-add path. Price replacement,
cache and batch reset, zero-size clearing, B-tree reinsertion, and public APIs remained unchanged.

| Item                 | Baseline                                                           | Candidate                                                          |
| -------------------- | ------------------------------------------------------------------ | ------------------------------------------------------------------ |
| Repository revision  | `e67a439364f5ea2c08e836e85507374ceeb31157`                         | Baseline revision plus the measured patch                          |
| Measured source tree | `ea1da17cb0d66fb911c035e8665ea871448f621c`                         | `e410781943a9c867c5786aff75aefe33a0cc10d4`                         |
| Executable SHA-256   | `acc072d1d9a2acd445992f68130903de6fc81680c03e02665581222076bfe9bc` | `d0eb66474ad835514d77493984b404dc5a8a744b0363ab1af3850784086590cb` |
| ELF build ID         | `a55d3682b2e6f094043a152c52cd5116195f0a08`                         | `0b8e55224e259f5210344cdf6fc50dc03e5d6462`                         |

Canonical replay-only `run_preloaded` was selected before viewing candidate timings because the
target had its largest profile share there, at 5.29%, and this boundary excludes setup from the
returned duration. Three fresh baseline sessions measured 14.343661167, 14.200984417, and
13.595796071 ms. Their 14.200984417 ms median and 5.266290514% full spread set the predeclared
threshold.

Three paired sessions alternated the immutable executables. Each run used an isolated Criterion
home, a 3-second warm-up, a 5-second measurement target, and 50 samples. Accepted sessions recorded
no competing Cargo or Rust compiler work and minimum CPU idle from 96.47% to 97.22%. Sessions with
competing Rust work or CPU idle below the predeclared 95% floor were discarded.

| Pair order         | Baseline median | Candidate median |     Reduction |
| ------------------ | --------------: | ---------------: | ------------: |
| Baseline/candidate | 14.705979833 ms |  14.134475857 ms |  3.886201278% |
| Candidate/baseline | 14.955419750 ms |  13.287750143 ms | 11.150938155% |
| Baseline/candidate | 15.101249333 ms |  14.345504000 ms |  5.004521922% |

The median reduction was 5.004521922%. The result is no measurable change because pairs one and
three did not clear the 5.266290514% baseline spread. The immutable candidate matched all eight
exact canonical fingerprints in a clean session with 95.79% to 97.89% CPU idle. Focused tests
covered the same-ID direct replacement, different-ID fallback, and multi-order fallback with exact
order, price, size, side, and cache assertions. The production candidate and its focused tests were
removed. All three focused cases, the canonical workload matrix, rustfmt, Clippy, and Rustdoc with
the `defi` feature passed. This benchmark record also passed markdownlint and table normalization.

Do not select this same-ID direct value replacement again under the same implementation, toolchain,
workload, and noise conditions. Reconsider it only after a material implementation, dependency,
toolchain, or representative-workload change, or after reducing baseline spread enough to resolve
the observed range.

### 2026-08-30: Command-queue drain profile

The baseline was the signed `Document OrderBook L1 value replacement rejection` commit
`466cb9e9036e207de33c83294dcf294c5a29f3a9`. Fresh one-millisecond `gprofng` profiles covered all
four canonical scenarios under both benchmark boundaries. Book-ladder work, its B-tree operations,
and order-map operations were excluded before target selection.

The largest remaining production lead was `BacktestEngine::drain_command_queues`. The table reports
its inclusive share of all captured CPU samples. Build-process observations count matching Cargo,
Rust compiler, Clippy, and Make process rows in the one-second host samples.

| Scenario                | Boundary         | CPU samples | Drain share | Average CPU idle | Build-process observations |
| ----------------------- | ---------------- | ----------: | ----------: | ---------------: | -------------------------: |
| Replay only             | `run_preloaded`  |    14.970 s |       6.75% |           95.74% |                          0 |
| Replay only             | `load_build_run` |    15.681 s |       5.17% |           97.07% |                          0 |
| Scheduled market orders | `run_preloaded`  |    15.352 s |       5.03% |           97.07% |                          0 |
| Scheduled market orders | `load_build_run` |    15.135 s |       4.08% |           96.85% |                          0 |
| Passive limit orders    | `run_preloaded`  |    15.590 s |       3.81% |           94.15% |                        102 |
| Passive limit orders    | `load_build_run` |    15.419 s |       3.07% |           91.65% |                        104 |
| Bar EMA cross           | `run_preloaded`  |    15.225 s |       1.81% |           82.88% |                        195 |
| Bar EMA cross           | `load_build_run` |    15.656 s |       1.65% |           95.01% |                         55 |

Profile mode includes setup and fingerprint work outside the elapsed `iter_custom` boundary, so
these percentages identify a target but do not support an elapsed-time claim. Every profile
completed the canonical fingerprint checks. The later profiles ran alongside unrelated builds;
`gprofng` sampled only the benchmark process, while the host observations above record the shared
load that can affect elapsed-time repeatability.

| Item                 | Baseline                                                           |
| -------------------- | ------------------------------------------------------------------ |
| Repository revision  | `466cb9e9036e207de33c83294dcf294c5a29f3a9`                         |
| Measured source tree | `53e7fff4bdb1b79ab8655d8c7344c77c84f45b3c`                         |
| Executable SHA-256   | `01395c683933c2ebdbc81c12297b82815f37c2e2436a91432a66cd3e8b46a909` |
| ELF build ID         | `9727c4118397d3b55eef571912620d76b6dffce9`                         |

Canonical replay-only `run_preloaded` was selected because command-queue draining had its largest
profile share there and this boundary excludes setup from the returned duration. Within the
repeated run path, the direct work in the trading and data command drains accounted for 0.826
seconds against 10.516 seconds inclusive in `BacktestEngine::run`, a 7.854697604% actionable upper
bound. An empty-queue fast path would retain the thread-local borrows, emptiness tests, execution
event drain, and settling checks. The predeclared realistic removal estimate was 60% of the upper
bound, or 4.712818562% end to end.

Three fresh baseline runs used isolated homes, a 3-second warm-up, a 5-second measurement target,
50 samples, and the same immutable executable. Normal shared-host work continued during every run.

| Run  | Baseline median | Average CPU idle | Build-process observations |
| ---: | --------------: | ---------------: | -------------------------: |
|    1 | 14.415631417 ms |           63.86% |                        319 |
|    2 | 15.378694250 ms |           59.64% |                        359 |
|    3 | 15.223379333 ms |           56.09% |                        251 |

The 15.223379333 ms median and 6.326209262% full spread set the admission threshold. The
4.712818562% realistic removal estimate did not clear that threshold, so no production candidate,
candidate executable, paired comparison, or candidate fingerprint run was created. This campaign
establishes change-detection limits under normal shared-host load, not quiet-host absolute timing.
The 2026-11-02 revaluation below met the reduced-spread condition with a 0.719145376% fresh spread
and still rejected the candidate, because the direct drain share at current HEAD had fallen to
1.554196330%.

### 2026-08-30: Shared-host repeatability calibration

This calibration compared replay-only measurement controls at signed commit
`c16fceaac8f82954645e52a66705313510e1781a` on a permanently shared host. It did not profile
another target or change production code, tests, or the benchmark harness.

The adoption rule was fixed before timing. A candidate protocol had to preserve the canonical
fingerprints and reduce the five-run full spread by at least 50% relative to the unpinned control.
Fixed affinity was preferred when it qualified because it retained the existing duration. Longer
sampling could replace qualifying fixed affinity only by halving its spread again; if fixed affinity
failed, longer sampling could still qualify by halving the control spread.

| Item                 | Value                                                               |
| -------------------- | ------------------------------------------------------------------- |
| Repository revision  | `c16fceaac8f82954645e52a66705313510e1781a`                          |
| Measured source tree | `a0a49e5e7070f8bb583527856e259bff86c5a393`                          |
| Executable SHA-256   | `4ec258a07cb061a71bce87ae7795ed882eecb2e0045f090ca7a792cf2a0b57fb`  |
| ELF build ID         | `968af998aa4aa2b2c5098251765b53eb267547ae`                          |
| Rust                 | `rustc 1.98.0`, LLVM 22.1.8                                         |
| Cargo                | `cargo 1.98.0`                                                      |
| Cargo features       | Default empty `nautilus-backtest` feature set; standard precision   |
| Profile              | `bench-lto`: release, fat LTO, one codegen unit, full debug symbols |

The clean source tree was built with the command in [Reproduce the matrix](#reproduce-the-matrix),
and the executable was copied to a read-only path. The source and copied executable hashes matched;
every run rechecked the executable hash before and after execution. All 15 runs used isolated
Criterion homes and canonical replay-only `run_preloaded`. The benchmark preflight verified all
four scenarios under both canonical boundaries before registering the filtered case, and every run
completed those exact fingerprint checks.

The host remained the Threadripper 9980X system described above with Ubuntu 24.04.4 LTS and Linux
7.0.0-28-generic. SMT and boost remained enabled, and the 128 logical CPUs retained the `powersave`
governor. No host control changed. Affinity used logical CPU 63, the highest-numbered first SMT
thread in the process's allowed `0-127` set. It maps to core 63 on socket 0 and NUMA node 0; logical
CPU 127 is its SMT sibling.

| Configuration                       | Affinity | Warm-up | Measurement | Samples |
| ----------------------------------- | -------- | ------: | ----------: | ------: |
| Existing control                    | Unpinned |     3 s |         5 s |      50 |
| Fixed affinity                      | CPU 63   |     3 s |         5 s |      50 |
| Fixed affinity plus longer sampling | CPU 63   |     3 s |        15 s |     100 |

The interleaved order by round was:

- `control/fixed/long`
- `fixed/long/control`
- `long/control/fixed`
- `control/long/fixed`
- `long/fixed/control`

Normal concurrent host work continued throughout. Average CPU idle and CPU 63 utilization come
from one-second `mpstat` samples over each full Criterion process. Build-process observations sum
matching Cargo, Rust compiler, Clippy, and Make process rows across one-second samples; no run was
rejected for host load or timing.

| Round/order | Configuration                       | Median run time | Average CPU idle | CPU 63 utilization | Build-process observations |
| ----------: | ----------------------------------- | --------------: | ---------------: | -----------------: | -------------------------: |
|         1/1 | Existing control                    | 15.281284250 ms |           87.02% |              1.18% |                        174 |
|         1/2 | Fixed affinity                      | 14.741385667 ms |           86.02% |            100.00% |                        132 |
|         1/3 | Fixed affinity plus longer sampling | 14.840072056 ms |           88.40% |            100.00% |                        266 |
|         2/1 | Fixed affinity                      | 14.789702917 ms |           87.18% |            100.00% |                        112 |
|         2/2 | Fixed affinity plus longer sampling | 14.746318111 ms |           89.07% |            100.00% |                        236 |
|         2/3 | Existing control                    | 15.264372500 ms |           90.55% |              2.01% |                        109 |
|         3/1 | Fixed affinity plus longer sampling | 15.266930222 ms |           92.77% |            100.00% |                        165 |
|         3/2 | Existing control                    | 14.932666667 ms |           91.21% |              2.30% |                        100 |
|         3/3 | Fixed affinity                      | 15.200084333 ms |           92.88% |             96.27% |                         71 |
|         4/1 | Existing control                    | 15.107950083 ms |           94.19% |              2.10% |                         51 |
|         4/2 | Fixed affinity plus longer sampling | 15.194157611 ms |           90.58% |            100.00% |                        220 |
|         4/3 | Fixed affinity                      | 15.242091583 ms |           88.26% |             95.81% |                        128 |
|         5/1 | Fixed affinity plus longer sampling | 15.004388833 ms |           91.78% |            100.00% |                        115 |
|         5/2 | Fixed affinity                      | 15.308534250 ms |           96.43% |            100.00% |                          4 |
|         5/3 | Existing control                    | 14.459969083 ms |           96.18% |              2.01% |                         10 |

Median range is the minimum to maximum of the five Criterion median point estimates. Full spread is
`(maximum - minimum) / median` across those estimates.

| Configuration                       | Median range                 | Median of medians | Full spread  | Spread reduction | Decision    |
| ----------------------------------- | ---------------------------- | ----------------: | -----------: | ---------------: | ----------- |
| Existing control                    | 14.459969083-15.281284250 ms |   15.107950083 ms | 5.436311095% |                - | Retain      |
| Fixed affinity                      | 14.741385667-15.308534250 ms |   15.200084333 ms | 3.731219978% |    31.364855458% | Not adopted |
| Fixed affinity plus longer sampling | 14.746318111-15.266930222 ms |   15.004388833 ms | 3.469732202% |    36.174877754% | Not adopted |

Neither candidate cleared the required 2.718155548% maximum spread. Retain the existing unpinned
3-second warm-up, 5-second measurement, and 50-sample controls on this permanently shared host.
Future optimization admission for this workload requires a conservative expected end-to-end effect
of at least twice the retained fresh spread, or 10.872622191%. This is the practical detection floor
until another calibration establishes a qualifying protocol.

### 2026-08-30: Pending queue snapshot

The baseline was the signed `Document OrderBook L1 value replacement rejection` commit
`1f7d5a12896f6f53cce917293cb574d5b58d255f`. A one-millisecond `gprofng` profile of canonical
passive limit orders ranked `OrderMatchingEngine::adjust_l1_queue_on_price_move` at 2.365 seconds
inclusive across a 15.289-second process. Its main `BacktestEngine::run` descendant accounted for
1.863 seconds within the function's 10.096-second run stack and included 0.990 seconds in
`IndexMap<ClientOrderId, PriceRaw>::get_index_of` and 0.612 seconds in `Cache::order`. Profile mode
included setup and fingerprint work, and samples could not distinguish every map operation, so these
figures selected the target but do not support the elapsed-time claim.

The candidate captures each pending client order ID with its stored price in a reusable scratch
vector before adjusting L1 queue positions. Iteration retains the `IndexMap` order and the same
captured price while avoiding the second lookup by client order ID. Side filtering, crossed and
equal-price transitions, closed-order and stale-entry cleanup, and pending snapshot promotion remain
unchanged. The scratch vector retains capacity for the peak pending-order count.

| Item                               | Baseline                                                           | Candidate                                                          |
| ---------------------------------- | ------------------------------------------------------------------ | ------------------------------------------------------------------ |
| Repository revision                | `1f7d5a12896f6f53cce917293cb574d5b58d255f`                         | Baseline revision plus the measured patch                          |
| Measured source tree               | `dbcfb4da69522cea9197dc0be059f3f9aa234057`                         | `39d520056c7f922639414657217064fa57172522`                         |
| Canonical executable SHA-256       | `d0930d5c6f11900edb49cb4e4b244d1dcbb7c07d2e7fd97fb58b80231d11412c` | `e2ec640cc5e5d2e79aaa30984955c6186ab39363ba5e0c6abf2a3dc78714f461` |
| Canonical ELF build ID             | `b37a4bf1ad9b6c800e26bcc00ebb4ad30f0262e2`                         | `19d3cf907eba11fb8d179b6648b52419c161bc49`                         |
| Matching-engine executable SHA-256 | `0d8784d3939b27da3918400399e0a9b11fa2a66aedcf79b8eb483b649cac67c0` | `be1e964c8017a80c7e60eb64e173fde339da51002778c42362d82c34d982eac0` |
| Matching-engine ELF build ID       | `b187b760a3b5e73269dfbc76010207912fdf47b1`                         | `9472e9a6489e67585e28c99b32e8982264977f54`                         |

Five fresh baseline sessions measured 24.635, 24.909, 25.066, 25.099, and 25.110 ms. Their
25.066 ms median and 1.895% full spread established the fresh noise bound. The adoption threshold
was fixed at twice that spread, or 3.790%, before candidate timing. Canonical passive limit-order
`run_preloaded` was selected because it exercised the profiled queue path and excluded setup from
the returned duration.

Three paired sessions alternated the immutable executables. Each run used an isolated Criterion
home, a 3-second warm-up, a 5-second measurement target, and 50 samples. The accepted pairs finished
before unrelated Cargo work appeared and recorded 96.47% average CPU idle.

| Pair order         | Baseline median | Candidate median | Reduction |
| ------------------ | --------------: | ---------------: | --------: |
| Baseline/candidate |       25.129 ms |        22.245 ms |   11.477% |
| Candidate/baseline |       24.769 ms |        22.566 ms |    8.894% |
| Baseline/candidate |       24.800 ms |        21.729 ms |   12.383% |

The median baseline and candidate results were 24.800 and 22.245 ms, a 10.302% reduction. Every
pair cleared the 3.790% adoption threshold, so the optimization was retained. The immutable
executables matched all eight exact canonical fingerprints.

Separate matching-engine measurements used the existing
`matching_engine/queue_position/quote_l1_pending/{1,32,256}` cases. The table reports the median of
three Criterion point estimates for each immutable executable.

| Pending orders | Baseline median | Candidate median | Reduction |
| -------------: | --------------: | ---------------: | --------: |
|              1 |       161.58 us |        170.36 us |    -5.43% |
|             32 |       607.23 us |        367.94 us |    39.41% |
|            256 |       4.1747 ms |        2.1106 ms |    49.44% |

The one-order result did not reproduce the end-to-end direction and is not used as evidence for the
optimization. The 32-order and 256-order cases show that the removed lookup scales with pending
queue size; the canonical passive workload supplies the adoption evidence. The canonical workload
matrix, focused L1 queue-position and queue-invariant tests, rustfmt, and Clippy passed after the
change. This documentation does not alter either measured executable.

### 2026-08-30: Current-HEAD profile

This profile covered the canonical matrix at signed commit
`3dee76e70e4dc66cf705a90629924ec22e5cb3ab`. The revision contains the retained pending-queue
optimization from parent `680e3c6a53` and the subsequent live-position snapshot persistence change.
The run built new executables from the source tree and did not reuse the parent's profiles,
binaries, or timings.

| Item                               | Value                                                              |
| ---------------------------------- | ------------------------------------------------------------------ |
| Repository revision                | `3dee76e70e4dc66cf705a90629924ec22e5cb3ab`                         |
| Measured source tree               | `e1e5d3a986578700ea928f674805224ce12c8dcd`                         |
| Canonical executable SHA-256       | `fd89586f7f42a4f0dea753762470733b0dc981ef1b94255d27c0099c4a1d4f81` |
| Canonical ELF build ID             | `f2bcddb09432240a71dac65a7743448edea2ba2e`                         |
| Matching-engine executable SHA-256 | `3e5b63e9345172e8194bc34381e444f9817f989f5a6a15d6a58753b66b9af10e` |
| Matching-engine ELF build ID       | `95edb939922685399a5ff94cac73f8b165caadd5`                         |

Both executables used Rust and Cargo 1.98.0, LLVM 22.1.8, standard precision, and the `bench-lto`
profile. Each executable was copied to a read-only path and its SHA-256 was checked before and after
use. The canonical build completed without another compiler or broad test running. The
matching-engine build overlapped unrelated sibling-checkout builds, so its build duration is
discarded. Timings below come only from direct execution of the copied immutable executable under
the declared shared-load regime. Direct execution listed the exact one-pending-order case before
measurement.

The 3.790% threshold in the preceding section came from twice the 1.895% spread of that quiet
canonical baseline session. It applies only to that retained comparison. The earlier shared-host
calibration set a 10.872622191% floor from twice its 5.436311095% spread. Repeated compiler and test
activity prevented a stable quiet window during this follow-up, so target admission used the
10.872622191% uncontrolled shared-load floor before any candidate timing. No result from this round
uses 3.790% as its adoption threshold.

`gprofng` collected a fresh 15-second profile for every canonical scenario and timing boundary from
the immutable current-HEAD executable. The first profile averaged 97.61% CPU idle without another
compiler or build process. The remaining seven used the declared shared-load regime, averaged
78.44%-91.00% idle, and recorded their concurrent build context. All eight runs preserved the
executable hash and passed the exact canonical fingerprints.

| Boundary         | Scenario                | Largest relevant profile result                              | Inclusive share | Decision                                                                                   |
| ---------------- | ----------------------- | ------------------------------------------------------------ | --------------: | ------------------------------------------------------------------------------------------ |
| `run_preloaded`  | Replay only             | `BookLadder::replace_l1`                                     |          36.65% | No safe small candidate; same-price node reuse and same-ID map replacement remain rejected |
| `load_build_run` | Replay only             | `BookLadder::replace_l1`                                     |          27.64% | Same rejected L1 replacement variants                                                      |
| `run_preloaded`  | Scheduled market orders | `BookLadder::replace_l1`                                     |          22.47% | Same rejected L1 replacement variants                                                      |
| `load_build_run` | Scheduled market orders | `BookLadder::replace_l1`                                     |          18.93% | Same rejected L1 replacement variants                                                      |
| `run_preloaded`  | Passive limit orders    | `BookLadder::replace_l1`; pending-queue adjustment was 7.24% |          18.24% | L1 variants rejected; pending-queue path already retained and below the floor              |
| `load_build_run` | Passive limit orders    | `BookLadder::replace_l1`; pending-queue adjustment was 6.07% |          16.10% | L1 variants rejected; pending-queue path already retained and below the floor              |
| `run_preloaded`  | Bar EMA cross           | Canonical-result array normalization                         |          17.97% | Outside the elapsed timer; largest production result was below the floor                   |
| `load_build_run` | Bar EMA cross           | Canonical-result array normalization                         |          16.35% | Outside the elapsed timer; largest production result was below the floor                   |

The fresh load-path `parse_price` share reached 8.70%, `IdsGenerator::generate_trade_id` reached
6.96%, and command-queue draining remained below the shared-load floor. The ID generator is already
optimized, and the command-queue empty fast path remains unchanged. Link-time optimization folded
identical standard-hash monomorphizations under one displayed symbol, including calls from distinct
order and book maps, so those samples do not identify one source-level target. No different
production bottleneck had a conservative removable share comfortably above 10.872622191%. This
round therefore stops without a production candidate or paired candidate timing.

The retained pending-queue microbenchmark needed a repeatability bound before its earlier -5.43%
one-order point estimate could be classified. Five fresh current-HEAD sessions ran the existing
`matching_engine/queue_position/quote_l1_pending/1` case from the immutable matching-engine
executable. Each session used a separate Criterion result directory, a 3-second warm-up, a 5-second
measurement target, 50 samples, and per-process ASLR disablement. The shared host averaged 60.07%
CPU idle during these sessions.

| Session | Criterion point estimate |
| ------: | -----------------------: |
|       1 |               175.885 us |
|       2 |               174.181 us |
|       3 |               178.234 us |
|       4 |               183.288 us |
|       5 |               178.874 us |

The 178.234 us median and 174.181-183.288 us range give a 5.109% full spread. Twice that spread is
10.218%, still below the existing 10.873% shared-load admission floor. The prior -5.43% direction is
within practical repeatability noise and does not establish a one-order regression. It also does not
prove that a smaller effect is absent. The 32-order and 256-order scaling results remain explanatory;
the retained canonical end-to-end comparison remains the adoption evidence.

### 2026-09-04: Typed batch input

The baseline was the `Stream backtest data lazily across multiple data configs` commit. The
candidate adds `BacktestEngine::add_data_batch`, which stores a homogeneous `DataBatch` in the
replay iterator without constructing per-item `Data` values, and routes `add_data` through the same
validation and bookkeeping. This record establishes the first typed rows of the canonical matrix;
the earlier dated records predate them.

| Item                 | Baseline                                                           | Candidate                                                          |
| -------------------- | ------------------------------------------------------------------ | ------------------------------------------------------------------ |
| Repository revision  | `ec1894d6fab4fb3768caadbcd6ab6956e0568f13`                         | Baseline revision plus the measured patch                          |
| Measured source tree | `c4870b8b94356ab080c23f8b64e0cb75f53c85e0`                         | `1635c1b51a7dac1ae93810bce550273bb8b938fd`                         |
| Executable SHA-256   | `f4607a58bb7966167bb163e0de3bd1b78f22e4ad817f5acd31c9a401b13435f5` | `b1f2e5dc7cea1b562c599ac3e6abbc8f1c3cb77b585fe00a80761e50848291a1` |
| ELF build ID         | `9dc0cb2b64f08a95cbe0568cddcd4270f9719747`                         | `45fee22becea1c54db8108afce7301eddfeac069`                         |

Documentation edits after the build do not alter the measured candidate executable. Three rounds
followed the rotated scenario order from the reproduce loop. Within each scenario, the baseline
legacy case, the candidate legacy case, and the candidate typed case ran back to back, each with a
3-second warm-up, a 5-second measurement target, 50 samples, and an isolated Criterion home. Each
row reports the median of the three round medians, and a band is the range of those medians. No
Cargo work ran during the session.

The first comparison checks the legacy `add_data` path after its bookkeeping moved into a shared
function. Every candidate median falls inside or below its baseline band except bar EMA cross under
the full boundary, where the candidate rounds overlap the baseline rounds. The path did not regress.

| Scenario                | Boundary            | Baseline median | Baseline band, spread  | Candidate median | Change |
| ----------------------- | ------------------- | --------------: | ---------------------- | ---------------: | -----: |
| Replay only             | Preloaded `run()`   |       14.761 ms | 14.664-15.214 ms, 3.7% |        14.631 ms | -0.88% |
| Scheduled market orders | Preloaded `run()`   |       16.362 ms | 15.553-16.899 ms, 8.2% |        16.111 ms | -1.53% |
| Passive limit orders    | Preloaded `run()`   |       22.097 ms | 21.913-22.437 ms, 2.4% |        22.127 ms | +0.14% |
| Bar EMA cross           | Preloaded `run()`   |       21.956 ms | 21.857-22.378 ms, 2.4% |        22.040 ms | +0.38% |
| Replay only             | Full load/setup/run |       21.333 ms | 21.099-21.851 ms, 3.5% |        21.166 ms | -0.78% |
| Scheduled market orders | Full load/setup/run |       23.195 ms | 22.501-23.748 ms, 5.4% |        22.893 ms | -1.30% |
| Passive limit orders    | Full load/setup/run |       29.054 ms | 28.567-29.078 ms, 1.8% |        28.470 ms | -2.01% |
| Bar EMA cross           | Full load/setup/run |       29.117 ms | 28.845-29.188 ms, 1.2% |        29.282 ms | +0.57% |

The second comparison runs typed and legacy input on the candidate executable. Both modes matched
every exact canonical fingerprint, and the correctness test found no divergence between their
canonical results. Every typed row's round medians overlap the legacy row's round medians. The typed
mode carries a small structural cost on this fixture: it merges a quote stream and a bar stream
through the replay heap, while the legacy mode replays one mixed stream on the single-stream path.

| Scenario                | Boundary            | Legacy median | Typed median | Typed band, spread      | Change |
| ----------------------- | ------------------- | ------------: | -----------: | ----------------------- | -----: |
| Replay only             | Preloaded `run()`   |     14.631 ms |    15.061 ms | 14.875-15.440 ms, 3.8%  | +2.94% |
| Scheduled market orders | Preloaded `run()`   |     16.111 ms |    16.072 ms | 16.000-16.521 ms, 3.2%  | -0.24% |
| Passive limit orders    | Preloaded `run()`   |     22.127 ms |    21.962 ms | 21.959-22.537 ms, 2.6%  | -0.74% |
| Bar EMA cross           | Preloaded `run()`   |     22.040 ms |    22.344 ms | 22.242-22.853 ms, 2.7%  | +1.38% |
| Replay only             | Full load/setup/run |     21.166 ms |    21.406 ms | 21.386-21.777 ms, 1.8%  | +1.13% |
| Scheduled market orders | Full load/setup/run |     22.893 ms |    23.838 ms | 22.705-25.178 ms, 10.4% | +4.13% |
| Passive limit orders    | Full load/setup/run |     28.470 ms |    29.310 ms | 28.354-29.526 ms, 4.0%  | +2.95% |
| Bar EMA cross           | Full load/setup/run |     29.282 ms |    29.033 ms | 29.032-29.579 ms, 1.9%  | -0.85% |

The typed path was retained. Its benefit on this fixture is loaded-data memory rather than replay
time: the canonical workload holds 20,000 items, so the representation difference is small against
the run itself.

#### Representation size and loaded-data memory

`Data` stores every item at the size of its largest inline variant, while a typed batch stores each
item at its own size. The sizes below are `size_of` results for the standard-precision build on this
host.

| Type                | Bytes | Storage in `Data` |
| ------------------- | ----: | ----------------- |
| `Data`              |   168 | Enum              |
| `DataRef`           |    16 | Borrowed view     |
| `QuoteTick`         |    96 | Inline            |
| `TradeTick`         |   112 | Inline            |
| `Bar`               |   160 | Inline            |
| `OrderBookDelta`    |    96 | Inline            |
| `OrderBookDeltas`   |    72 | Boxed             |
| `OrderBookDepth`    | 1,088 | Boxed             |
| `MarkPriceUpdate`   |    48 | Inline            |
| `IndexPriceUpdate`  |    48 | Inline            |
| `FundingRateUpdate` |    72 | Inline            |
| `OptionGreeks`      |   160 | Inline            |
| `InstrumentStatus`  |    64 | Inline            |
| `InstrumentClose`   |    56 | Inline            |

Loaded-data memory was measured with a temporary program that built the same items as a
`Vec<Data>` and as a `BatchView<T>` in separate processes, then read the process high-water mark
(`VmHWM`) before and after construction. GNU `time` maximum resident set sizes agreed within 1.4%.
Each row is the median of three runs.

| Payload          |     Items | `Vec<Data>` | `BatchView<T>` | Bytes per item | Reduction |
| ---------------- | --------: | ----------: | -------------: | -------------- | --------: |
| `QuoteTick`      | 1,000,000 |   166.0 MiB |       97.4 MiB | 174 to 102     |     41.4% |
| `OrderBookDepth` |   200,000 |   248.4 MiB |      213.3 MiB | 1,303 to 1,119 |     14.1% |

The quote reduction matches the 72-byte difference between `Data` and `QuoteTick`. The depth
reduction matches the 168-byte enum plus the allocator header that `Data::BookDepth` spends on
each boxed snapshot.

### 2026-11-02: Rejected L1 cache map ahash swap

The baseline was the signed `Add DataTester historical request controls` commit
`64bb2b8526fd66964125b40b5bbf0af060ed120a`, measured from a clean tree. The candidate changed the
`BookLadder` order cache field from `HashMap<u64, BookPrice>` to `ahash::AHashMap<u64, BookPrice>`
and nothing else; `ahash` was already a `nautilus-model` dependency. The host was the Threadripper
9980X system described above with kernel `7.0.0-38-generic`, the `powersave` governor on all 128
logical CPUs, SMT and boost enabled, per-process ASLR disablement, and an unpinned benchmark
thread. Rust and Cargo 1.99.1 built both `bench-lto` executables once for reuse with standard
precision and the default empty `nautilus-backtest` feature set. No `valgrind` installation was
present, so iai instruction counts were unavailable and sizing used a temporary Criterion
microbenchmark instead.

A fresh one-millisecond `gprofng` profile of canonical replay-only `run_preloaded` from the
immutable baseline executable captured 17.112 seconds of CPU samples. `BacktestEngine::run`
accounted for 10.406 seconds inclusive, and `BookLadder::replace_l1` for 3.258 seconds inclusive:
19.04% of captured samples and 31.31% of the `run` stack, keeping it the largest single production
lead. In this build the L1 cache insert appeared as its own unfolded symbol,
`hashbrown::map::HashMap<u64, BookPrice, RandomState>::insert`, with 0.487 seconds inclusive:
2.85% of captured samples and 4.68% of `run`. That share is the upper bound for the entire insert
cost, covering hashing, probing, and storage, so the hashing alone is materially smaller.

| Item                | Baseline                                                           | Candidate                                                          |
| ------------------- | ------------------------------------------------------------------ | ------------------------------------------------------------------ |
| Repository revision | `64bb2b8526fd66964125b40b5bbf0af060ed120a`                         | Baseline revision plus the measured patch                          |
| Executable SHA-256  | `1b7b32e4ced97f4a23488c700f49284be075395d2e5ebd5a08d0a2ed39cbda7f` | `c965e4da58d8793e0b3c2f8ced4866ea7f4f2838fc84cc2debc479ff2ebac754` |
| ELF build ID        | `f2b70927db12bba7c9f588e57e8d24e835c92945`                         | `3caa3557280a46e9f10974e3e6a400a8a5f74663`                         |

Three fresh baseline sessions on the immutable baseline executable measured 10.565264,
10.773944, and 10.914549 ms. Their 10.773944 ms median and 3.241947562% full spread set the fresh
noise band. Sessions averaged 87% to 89% CPU idle under the normal desktop workload with no
concurrent build process, which is quieter than the shared-load regime behind the 10.872622191%
floor but noisier than the quietest recorded sessions.

Sizing used a temporary Criterion benchmark, since removed from the tree. Its quote batch case
drove 1,000 L1 quote replacements, or 2,000 `replace_l1` calls, through `OrderBook::
update_quote_tick` with a deterministic price walk. Three alternated rounds measured:

| Round | Baseline median | Candidate median |
| ----- | --------------: | ---------------: |
|     1 |    69.056 us    |    74.137 us     |
|     2 |    70.773 us    |    75.744 us     |
|     3 |    71.303 us    |    76.048 us     |

The candidate was 4.7 to 5.1 us slower in every round, about 7% of the path, with baseline and
candidate executables alternating within each round. An isolated map
case timing 1,000 clear-plus-insert cycles of the same side-constant key measured 9.229 us with
the standard hasher and 9.484 us with ahash, a 2.7% ahash deficit. The expected integer-key
hashing advantage does not materialize on the steady-state clear-and-insert pattern; the map and
table work around it offsets the cheaper hash function.

Three paired sessions then alternated the immutable executables for canonical replay-only
`run_preloaded`. Each run used an isolated Criterion home, a 3-second warm-up, a 5-second
measurement target, and 50 samples.

| Pair order         | Baseline median | Candidate median | Change |
| ------------------ | --------------: | ---------------: | -----: |
| Baseline/candidate |       10.979 ms |        11.110 ms | +1.19% |
| Candidate/baseline |       10.653 ms |        11.107 ms | +4.27% |
| Baseline/candidate |       10.331 ms |        11.229 ms | +8.71% |

The candidate was slower in all three pairs, with a median 4.27% regression that matches the
microbench direction. Every session executed the canonical fingerprint verification before
timing and passed, so the candidate preserved every exact semantic fingerprint. All 402 focused
order-book unit tests passed on the candidate source. The candidate was removed and the
temporary benchmark deleted.

Do not select the ahash swap for the `BookLadder` order cache again under the same hasher
implementation, toolchain, and workload. The profile bounds the whole cache-insert cost near 5%
of `run`, the swap measured no faster on the isolated operation, and both the L1 replacement path
and the canonical workload regressed. Reconsider only after a material hasher or hashbrown
dependency change, a toolchain change that alters standard-hash code generation, or a
representative-workload change that grows the cache-insert share.

### 2026-11-02: Empty command-queue fast path revaluation

The 2026-08-30 command-queue profile left the empty fast path unimplemented because its
4.712818562% realistic estimate did not clear that day's 6.326209262% shared-host spread. This
round re-established the baseline, profile, and admission decision at current HEAD. No production
code, test, or harness change resulted.

| Item                 | Baseline                                                           |
| -------------------- | ------------------------------------------------------------------ |
| Repository revision  | `25217eea5d3b1ccad4c41c2765400c577541180f`                         |
| Measured source tree | `c022d6583b19ff56aeebf5d4fabf643f977368dd`                         |
| Executable SHA-256   | `c0e456a7e55b8526acbf32371e7507f763670c1cdd25fc264a6b5bbf66a8945d` |
| ELF build ID         | `162e729ddb316aef1cf5da8266b8eda780bfaca1`                         |

Rust and Cargo 1.99.1 built the executable once from the clean tree with standard precision, the
default empty `nautilus-backtest` feature set, and `bench-lto`. The executable was copied to a
read-only path, and every session verified its SHA-256 before and after execution and completed
the canonical fingerprint checks. The host remained the Threadripper 9980X system with kernel
`7.0.0-38-generic`, the `powersave` governor on all 128 logical CPUs, SMT and boost enabled,
per-process ASLR disablement, and an unpinned benchmark thread. Each session ran canonical
replay-only `run_preloaded` with a 3-second warm-up, a 5-second measurement target, 50 samples,
and an isolated Criterion home. Compiler observations count cargo, rustc, clippy-driver, and
linker process names in one-second host samples.

A fresh one-millisecond `gprofng` profile of the immutable executable captured 17.110 seconds of
CPU samples. `BacktestEngine::run` accounted for 9.973 seconds inclusive, or 58.29%.
`BacktestEngine::drain_command_queues` accounted for 0.641 seconds inclusive: 3.7463% of captured
samples and 6.4274% of the `run` stack. The direct trading and data command drains accounted for
0.155 seconds inclusive (`drain_trading_cmd_queue` 0.054 seconds, `drain_data_cmd_queue` 0.101
seconds), or 1.554196330% of `run`. This replaces the 2026-08-30 actionable upper bound of
7.854697604%: the direct drain share at current HEAD is roughly one fifth of its August value, so
the August lead no longer holds at this revision. A fast path keeps the thread-local emptiness
tests, settling checks, and exec client event drain, so the predeclared 60% removal factor gives
a realistic estimate of 0.932517798% end to end. `BookLadder::replace_l1` remained the largest
single production lead at 18.4278% of captured samples.

Three initial baseline sessions measured 10.672696937, 10.596332500, and 10.618776063 ms at
95.77% to 96.60% average CPU idle with at most seven compiler observations. Their 10.618776063 ms
median and 0.719145376% full spread give a 1.438290751% threshold at twice the spread. One
further session overlapped concurrent compiler work from a sibling checkout, averaged 94.96% CPU
idle, and was discarded. The admission rule was then fixed before further timing: twice the full
spread of five further consecutive quiet sessions.

| Session | Baseline median | Average CPU idle | Compiler observations |
| ------: | --------------: | ---------------: | --------------------: |
|       1 | 10.131573625 ms |           97.96% |                     0 |
|       2 |  9.890054500 ms |           97.95% |                     0 |
|       3 | 10.243396125 ms |           97.65% |                     0 |
|       4 | 10.513002063 ms |           97.40% |                     0 |
|       5 | 10.582035687 ms |           96.87% |                     0 |

The five sessions produced a 10.243396125 ms median and a 6.755388336% full spread, with medians
drifting upward through the set. Session-to-session drift dominates the band even near 98% average
CPU idle, so the predeclared admission threshold is 13.510776671%.

The 0.932517798% realistic estimate does not clear that threshold and does not clear the tighter
1.438290751% threshold from the initial trio. The full 1.554196330% bound barely reaches that
tighter threshold, and no fast path can remove it because the emptiness tests, settling checks,
and exec client event drain remain. No candidate patch, executable, or paired comparison was
produced. Reconsider an empty command-queue fast path after a material replay-loop or
queue-implementation change regrows the direct drain share, or after a calibration establishes a
protocol that resolves end-to-end effects below 1% on this host.

### 2026-11-28: L1 replacement, depth snapshots, and queue-position updates

One-millisecond `gprofng` sampling identified two order book hotspots at baseline revision
`3891d59f82d88ae7e2422f53a0b0cf92599d13bb`. A second replay profile after both ladder changes
identified the queue-position update. CPU percentages use the timed `BacktestEngine::run` stack
for each workload. Each elapsed-time comparison isolates one change against its immediate predecessor.

| Workload              | Function                                           | Run CPU | Change                                               | Time reduction   |
| --------------------- | -------------------------------------------------- | ------: | ---------------------------------------------------- | ---------------: |
| Canonical replay      | `BookLadder::replace_l1`                           | 32.35%  | Keep the B-tree root allocation across price changes | 16.35% (3 pairs) |
| 1,000 depth snapshots | `BookLadder::add`                                  | 66.53%  | Combine order ID and price-level lookups             | 6.65% (8 pairs)  |
| Canonical replay      | `OrderMatchingEngine::decrement_l1_queue_on_quote` | 6.45%   | Skip updates when no orders are tracked              | 5.25% (3 pairs)  |

The [August same-price experiment](#2026-08-29-rejected-same-price-l1-node-reuse) updated a level
only when the incoming price matched. This change still removes and reinserts the level at any price.
Allocation and free accounted for 0.439 of the 0.962 seconds sampled in L1 replacement.

Three sessions on the original baseline had a 1.57% spread for replay and 1.92% for depth.
The isolated depth comparison used the build with only the L1 change as its baseline. In the
first three pairs, the 5.00% median reduction was within the 5.92% spread of that build's depth
times. Five additional pairs brought the median reduction to 6.65%. All eight pairs improved,
by 3.03% to 9.65%, and the baseline and candidate session ranges did not overlap.

Three separate pairs compared the combined changes directly with the original baseline. Each
pair measured `run()` with preloaded data and the full CSV load, engine build, data registration,
and run. All eight scenario and input combinations matched their checked-in
references. Baseline and candidate produced byte-identical [result exports](../../../docs/developer_guide/benchmarking.md#canonical-backtest-workloads).
For every row and timing boundary, the slowest candidate session was faster than the fastest baseline.

| Scenario                | Input  | Preloaded baseline (ms) | Candidate (ms) | Reduction | Full baseline (ms) | Candidate (ms) | Reduction |
| ----------------------- | ------ | ----------------------: | -------------: | --------: | -----------------: | -------------: | --------: |
| Replay only             | Legacy | 10.899                  | 8.929          | 18.08%    | 15.757             | 14.139         | 10.26%    |
| Replay only             | Typed  | 11.537                  | 9.295          | 19.44%    | 16.455             | 14.053         | 14.60%    |
| Scheduled market orders | Legacy | 11.918                  | 10.105         | 15.21%    | 17.090             | 15.064         | 11.85%    |
| Scheduled market orders | Typed  | 12.579                  | 10.451         | 16.92%    | 17.621             | 15.288         | 13.24%    |
| Passive limit orders    | Legacy | 21.006                  | 18.020         | 14.22%    | 26.086             | 22.802         | 12.59%    |
| Passive limit orders    | Typed  | 21.744                  | 18.591         | 14.50%    | 26.995             | 23.401         | 13.31%    |
| Bar EMA cross           | Legacy | 18.493                  | 16.372         | 11.47%    | 23.999             | 22.178         | 7.59%     |
| Bar EMA cross           | Typed  | 19.037                  | 16.762         | 11.95%    | 24.707             | 22.509         | 8.90%     |

Legacy preloaded replay ranged from 10.738 to 10.942 ms at baseline and 8.870 to 9.064 ms with
the changes. The share of replay CPU in L1 replacement fell to 21.13%.

In the 20,000-event synthetic workloads, single-stream replay took 19.65% less time, four-stream
replay across two instruments took 19.16% less, and alternating market orders took 8.18% less.
For 1,000 depth snapshots the reduction was 9.98%. The session ranges overlapped for 1,000 L2
delta events and for 4,000 accumulating market orders.

The 20,000-event passive-order case improved by 2.47%. Its baseline spent 34.42% of run CPU in
`queue_order_side`. The matcher looks up indexed orders in the cache to get their side and remove
closed or missing orders.

| Executable identity | Baseline                                                           | Combined candidate                                                 |
| ------------------- | ------------------------------------------------------------------ | ------------------------------------------------------------------ |
| Source tree         | `6832da8290c9f41b0a6a30292e8fa9f12341df9e`                         | `08b6e26e4daac469e4c47d099494dd7e9d1f47f6`                         |
| SHA-256             | `bf05b25d5421bbf27a095b81066d5365a80dc0aacc6605727b35bfbdbd0b6729` | `0438e7b95e0778ec33bf1df5b1ebc94176334be7e565faa8e146a2c73e651838` |
| ELF build ID        | `fc9f016aec23f1e96efbd410a203e0a3d8bc370f`                         | `98afe3a2412304a6c1e0e48886a730edc1e42675`                         |

Rust 1.100.0 built all five executables with standard precision and the `bench-lto` profile.
The Threadripper 9980X ran Linux 7.0.0-43-generic with the `powersave` governor, SMT and boost
enabled, and ASLR disabled per process. Each process used CPU 40 and `RAYON_NUM_THREADS=1`.
Across the six combined timing sessions, the host averaged 97.75% idle and CPU 40's SMT sibling
averaged 99.75% idle. No host sample recorded a build process.

To repeat the comparison, use the [matrix build command](#reproduce-the-matrix) and save the executable
from `target/bench-lto/deps/engine-*` for each revision. Run both executables in three pairs,
baseline first in pairs one and three. From the repository root, set `ENGINE` to the saved executable path and
export `CRITERION_HOME` with a separate directory for each session. Read `median.point_estimate` from
each session's `new/estimates.json` and take the median of the three sessions for each executable.

```bash
cases='canonical/(run_preloaded|load_build_run)/|data_routes/(depth|l2_deltas)/1000$'
cases+='|position_history/accumulating_market_orders/4000$'
cases+='|run/(market_data_replay(_4_streams_2_instruments)?|passive_limit_orders|alternating_market_orders)/20000$'
TEST_DATA_ROOT_PATH="$PWD" RAYON_NUM_THREADS=1 \
    taskset -c 40 setarch "$(uname -m)" -R "$ENGINE" --bench "$cases" \
    --warm-up-time 1 --measurement-time 2 --sample-size 15 --noplot
```

### 2026-11-29: Idle matching, L1 order cache, and batch registration

The baseline revision was `159a0510f8a71c1beb4843a0fc03e43f5fee406c`.
One-millisecond GNU `gprofng` samples under the canonical benchmark's timed `BacktestEngine::run` calls attributed
24.02% of CPU to `BookLadder::replace_l1`, 16.46% to `OrderMatchingEngine::iterate_with_mode`,
and 7.85% to `BacktestDataIterator::peek`.

Each isolated comparison used three pairs of runs against the preceding implementation.

- **Idle matching.** The matcher skips order maintenance and matching when there are no orders, pending state,
  price overrides, or expirations to process. It still processes trade queues and synchronizes both book prices.
  The first idle check probed the price-time order iterator and slowed passive-order replay by 6.94%. Checking the
  six order collections directly removed that regression and cut preloaded replay time by 20.48% against the baseline.
- **L1 order cache.** After the matching change, inserting the order ID into the ladder cache consumed 6.87% of replay
  CPU. Updating the sole entry in place when its ID matches cut a further 8.12% from preloaded replay time.
- **Batch registration.** With both replay changes, market-data client registration checks accounted for 0.184 of the
  0.317 seconds sampled in engine construction during full typed replay. Reusing the previous instrument within each
  batch cut 6.16% from full legacy replay, against a 0.67% baseline spread. Full typed replay improved 4.56% at the
  median, with one slower pair.

Each time below is the median of three session medians, in milliseconds. For all 16 canonical cases, the slowest
candidate session finished ahead of the fastest baseline session. The baseline and candidate produced byte-identical
[result and reference exports](../../../docs/developer_guide/benchmarking.md#canonical-backtest-workloads)
for all 13 exported workloads.

| Scenario                | Input  | Preloaded baseline | Candidate | Reduction | Full baseline | Candidate | Reduction |
| ----------------------- | ------ | -----------------: | --------: | --------: | ------------: | --------: | --------: |
| Replay only             | Legacy |              9.339 |     6.712 |    28.13% |        14.503 |    11.389 |    21.47% |
| Replay only             | Typed  |              9.952 |     7.258 |    27.07% |        14.875 |    11.577 |    22.17% |
| Scheduled market orders | Legacy |             10.420 |     7.990 |    23.32% |        15.902 |    12.683 |    20.24% |
| Scheduled market orders | Typed  |             11.144 |     8.544 |    23.33% |        15.974 |    12.821 |    19.73% |
| Passive limit orders    | Legacy |             18.729 |    17.507 |     6.52% |        24.056 |    22.284 |     7.36% |
| Passive limit orders    | Typed  |             19.332 |    17.870 |     7.56% |        24.240 |    23.032 |     4.99% |
| Bar EMA cross           | Legacy |             16.986 |    14.380 |    15.35% |        22.898 |    19.987 |    12.71% |
| Bar EMA cross           | Typed  |             17.388 |    15.019 |    13.63% |        23.021 |    20.231 |    12.12% |

In the 20,000-event controls, single-stream replay took 22.91% less time, four-stream replay across two instruments
took 22.45% less, and alternating market orders took 10.24% less. The reductions were 16.28% for 1,000 L2 deltas and
2.83% for 4,000 accumulating market orders. Session ranges overlapped for 1,000 depth snapshots and 20,000-event
passive orders. In the latter control, `OrderMatchingEngine::queue_order_side` consumed 36.13% of baseline run CPU.
Its callers use the order side and remove stale queue entries for missing or closed orders.

| Executable identity | Baseline                                                           | Combined candidate                                                 |
| ------------------- | ------------------------------------------------------------------ | ------------------------------------------------------------------ |
| Source tree         | `f0e5713c59802f45615bbd3f06d568ea1373ccd6`                         | `6bb8afe66f0d3679bdfe8d9c79299b898052a4e3`                         |
| SHA-256             | `43f92673f62ba49ffa5cb6770ba97ff07057b680db5b52885e75ab41e16f1f36` | `9241ba298e0313b3754deb5177daf9211588c15fa76b65b237b195cbfcb9616a` |
| ELF build ID        | `aef020a6fe73fb333334d6cbc9220653d2d7e19c`                         | `a4b80d40982730542a15c6647d2aad9217af81af`                         |

Rust 1.100.0 built all six executables with standard precision and `bench-lto`. The Threadripper 9980X ran Linux
7.0.0-43-generic. Each session switched CPU 16 from `powersave` to `performance` and restored it afterward.
Five-second samples across the six combined sessions recorded 98.26% average host idle time and 99.32% idle time
on CPU 16's SMT sibling. No sample recorded a Cargo, rustc, rust-lld, or Clang process.

To repeat the comparison, use the [November 28 procedure](#2026-11-28-l1-replacement-depth-snapshots-and-queue-position-updates)
with `taskset -c 16` and the `performance` governor on that CPU.

### 2026-12-02: Synthetic bar trade identifiers

One-millisecond `gprofng` profiles of `c44835296360074146b048771897d9de09563926` attributed
[3.8%, 11.1%] of preloaded run CPU to trade ID generation for synthetic `LAST` and `MID` bar trades.
L1 book updates from these trades use price, size, and timestamp. Passing those fields directly to
the book removes the temporary trade tick and keeps the counter advance that preserves later fill IDs.

Comparisons ran on an AMD Ryzen 9 7950X with Linux 6.8.0-151-generic, Rust 1.100.1, standard precision,
and `bench-lto`. Benchmarks used CPU 12, the `powersave` governor, ASLR disabled per process, and
`RAYON_NUM_THREADS=1`. During the six sessions, the host averaged 91.85% idle and the CPU's SMT
sibling averaged 99.36% idle. Before and after snapshots found no compiler processes.

| Executable identity | Baseline                                                           | Candidate                                                          |
| ------------------- | ------------------------------------------------------------------ | ------------------------------------------------------------------ |
| SHA-256             | `aff007668e9fba1b231de6984607fc12dc653a06fdd524484128400892044237` | `4c30027c68ef325d576648d68265a560d2fc1b3fe7feeb337a96a3942f275bc1` |
| ELF build ID        | `0eb0f848474aaa644e0d54bd08067ba216f65513`                         | `1abc5e0cdb3373da5fb74ed6a5bf261ef539c209`                         |

Three alternating pairs used a 1-second warm-up, a 2-second measurement target, and 15 samples per
case. Each time in the table is the median of three Criterion session medians, in milliseconds.

| Scenario                | Input  | Preloaded baseline | Candidate | Reduction | Full baseline | Candidate | Reduction |
| ----------------------- | ------ | -----------------: | --------: | --------: | ------------: | --------: | --------: |
| Replay only             | Legacy |              8.591 |     7.763 |     9.63% |        14.397 |    12.980 |     9.84% |
| Replay only             | Typed  |              9.029 |     8.422 |     6.73% |        13.916 |    12.678 |     8.90% |
| Scheduled market orders | Legacy |             10.607 |     9.331 |    12.03% |        16.263 |    14.710 |     9.55% |
| Scheduled market orders | Typed  |             10.752 |    10.041 |     6.61% |        15.597 |    14.783 |     5.22% |
| Passive limit orders    | Legacy |             21.237 |    18.818 |    11.39% |        26.849 |    24.043 |    10.45% |
| Passive limit orders    | Typed  |             21.419 |    19.521 |     8.86% |        26.567 |    24.023 |     9.58% |
| Bar EMA cross           | Legacy |             18.111 |    17.529 |     3.21% |        23.893 |    22.853 |     4.35% |
| Bar EMA cross           | Typed  |             18.530 |    18.302 |     1.23% |        23.887 |    23.124 |     3.19% |

For all 16 canonical cases, the slowest candidate session finished ahead of the fastest baseline
session. All 13 exported workloads produced byte-identical
[result and reference exports](../../../docs/developer_guide/benchmarking.md#canonical-backtest-workloads).

The 1,000-event `LAST` bar route took 13.58% less time. Median changes for the other routes were
-0.54% for bid/ask bars, -2.60% for L2 depth snapshots, and -1.97% for L2 deltas. In the 20,000-event
controls, median changes were +1.29% for single-stream replay, +0.51% for four-stream replay, and
+1.06% for passive limit orders. The single-stream session ranges were disjoint. The four-stream
and passive order session ranges overlapped.

The largest remaining costs in the post-change legacy profiles included:

- Data-engine dispatch in preloaded replay (19.57% of run CPU).
- L1 book replacement in preloaded replay (14.97% of run CPU, 14.54% at baseline).
- Order-side lookup during queue updates in preloaded passive limit orders (15.30%).
- Venue settlement in preloaded bar EMA cross (45.93%).
- CSV fixture loading in full replay (37.35%).

Use the [November 28 comparison procedure](#2026-11-28-l1-replacement-depth-snapshots-and-queue-position-updates)
with CPU 12 and the filter below. Use distinct Cargo target directories for the two source trees and
set `TEST_DATA_ROOT_PATH` to the absolute repository root containing the fixtures.

```bash
cases='canonical/(run_preloaded|load_build_run)/'
cases+='|data_routes/(bar_bid_ask/2000|(bar_last|depth|l2_deltas)/1000)$'
cases+='|run/(market_data_replay(_4_streams_2_instruments)?|passive_limit_orders)/20000$'
```

### 2026-12-16: Typed message dispatch

Typed publication leaves the empty 64-slot inline handler buffer in thread-local storage and moves
the heap allocation when the buffer has spilled. The baseline for timing and profiling was
`a552931a0fddbc6077289a9db2c1dfcf33de2323`. In preloaded legacy replay, one-millisecond `gprofng`
profiles attributed 3.47% of run CPU to copy routines under quote and bar dispatch at baseline and
1.16% with the change. Both shares include bar payload copies.

Rust 1.100.1 built the standard-precision `bench-lto` binaries. The Threadripper 9980X ran Linux
7.0.0-44-generic. Each run used CPU 36 under the `performance` governor, disabled ASLR per process,
and set `RAYON_NUM_THREADS=1`. CPU 36's SMT sibling averaged 99.71% idle during engine timing.

Each result is the median of three Criterion session medians. Pairs alternated execution order and
used a 1-second warm-up, a 2-second measurement target, and 15 samples. Baseline spread is the range
of its three session medians as a percentage of its median.

| Workload                        | Baseline  | Candidate | Reduction | Baseline spread |
| ------------------------------- | --------: | --------: | --------: | --------------: |
| Preloaded replay, legacy        |  6.327 ms |  5.874 ms |     7.16% |           0.35% |
| Preloaded replay, typed         |  6.664 ms |  6.365 ms |     4.49% |           1.16% |
| Full replay, legacy             | 11.023 ms | 10.564 ms |     4.16% |           1.17% |
| Full replay, typed              | 11.045 ms | 10.706 ms |     3.07% |           1.32% |
| Preloaded passive orders, typed | 16.734 ms | 15.673 ms |     6.34% |           2.32% |
| Four-stream replay              |  6.789 ms |  6.167 ms |     9.16% |           2.19% |
| L2 deltas                       |  0.341 ms |  0.317 ms |     7.00% |           1.38% |
| Quote, one handler              |   47.0 ns |   19.7 ns |    58.15% |           7.61% |
| Quote, 128 handlers             |  270.7 ns |  260.7 ns |     3.71% |           1.68% |
| Quote, nested fanout to 128     |  399.7 ns |  358.3 ns |    10.38% |           0.74% |

The comparison covered 25 engine cases and three quote dispatch cases. Session ranges were disjoint
for nine of the 16 canonical cases, including both preloaded replay cases. For preloaded legacy bar
EMA cross and the depth route, the medians differed by 0.01% and 0.19%, within baseline spread.

Full legacy passive orders and the 20,000-event passive-order case initially took 1.26% and 1.18%
longer at the median, with mixed pair directions. Three further pairs used a 2-second warm-up, a
4-second target, and 25 samples. The medians fell 5.93% and 0.69%, against baseline spreads of
3.90% and 1.38%, respectively.

Baseline and candidate produced byte-identical
[result and reference exports](../../../docs/developer_guide/benchmarking.md#canonical-backtest-workloads)
for 13 standard-precision workloads and eight high-precision workloads.

| Executable identity | Baseline                                                           | Candidate                                                          |
| ------------------- | ------------------------------------------------------------------ | ------------------------------------------------------------------ |
| Engine SHA-256      | `a4d5af6a1723f9c1d8a2fdf6651074c2f5ac5084c166ecd2bbd1222ed8909831` | `8adac2537d533e4b3ea9096ce10f872c77277b7456a6c5b0896b5dfe325b60d9` |
| Engine ELF build ID | `14113f0da850af8c42093721da31f38eff8cd0a7`                         | `482273750c443aea5d43f526c4068f6b73fd6bb9`                         |
| Msgbus SHA-256      | `b400a695831c7351e24eb9c4dc1fb09a86aac32ba7ca7b1452dcb135e85f572d` | `83b4f4395a3db416678a59a50764ecf8341778cace30730d4a13ce467c043739` |
| Msgbus ELF build ID | `51bd07fea335cbcd05b5db643d691b485a418d26`                         | `33f8de18a9e48066a3d37c0f2594da7c8823b58a`                         |

Use the [November 28 comparison procedure](#2026-11-28-l1-replacement-depth-snapshots-and-queue-position-updates)
with the CPU controls above and separate Cargo target directories. Set `TEST_DATA_ROOT_PATH` to the
absolute repository root containing the fixtures. For quote dispatch, copy the candidate's
`crates/common/benches/msgbus.rs` into the baseline tree before building both with
`--package nautilus-common --bench msgbus` and the same profile. Use the quote filter with the saved
`msgbus` executables and the passive filter for the longer confirmation pairs.

```bash
cases='canonical/(run_preloaded|load_build_run)/'
cases+='|data_routes/(bar_bid_ask/2000|(bar_last|depth|l2_deltas)/1000)$'
cases+='|run/(market_data_replay(_4_streams_2_instruments)?|passive_limit_orders|alternating_market_orders)/20000$'
cases+='|position_history/accumulating_market_orders/4000$'
quote_cases='^Message bus dispatch/publish_quote$|^Message bus quote fanout/(reentrant|steady)$'
passive_cases='canonical/load_build_run/passive_limit_orders$|/run/passive_limit_orders/20000$'
```

### 2026-12-16: Rejected replay optimizations

The iterator and dispatch trials use the original [typed dispatch baseline](#2026-12-16-typed-message-dispatch).
The depth and queue trials each use the build with typed dispatch as their baseline. Percentages compare
median elapsed times across alternating `bench-lto` sessions.

**Replay iterator.** Direct access to the sole cursor in an `IndexMap` cuts single-stream replay time
by 5.49% for 20,000 events but increases preloaded typed replay time by 3.07%. Typed replay takes
5.03% longer when the merge heap stores cursor slots and 2.03% longer when the iterator reads the
first hash map entry for a single stream.

**Typed dispatch.** Moving a spilled handler buffer into a local `SmallVec` slows steady publication to
128 subscribers by 11.78%. Returning the `SmallVec` directly from the thread-local borrow avoids that
slowdown but increases preloaded typed replay time by 3.26%.

**L2 depth snapshots.** All three ways of reusing `BookLevel` order maps cut replay time for 1,000
snapshots but slow delta processing. The last two populate vacant levels before normal order insertion.

| Order map reuse                | Depth time reduction | Control time increase        |
| ------------------------------ | -------------------: | ---------------------------- |
| Shared insertion callback      |               33.67% | 5.58% on managed JSON deltas |
| Prefill with `or_insert_with`  |               32.11% | 1.41% on native L2 deltas    |
| Insert through `Entry::Vacant` |               34.54% | 2.21% on native L2 deltas    |

**Simulated L1 queues.** A single ordered pass over pending orders alone leaves canonical passive replay
within noise. Updating only tracked quantities in place slows the 20,000-event passive case by 1.83%.
Combining both changes cuts matching time by 57.26% for 1,000 quotes with 256 tracked orders.
Standard-precision preloaded passive replay takes 2.93% less time with legacy input and 4.02% less
with typed input.

High-precision replay without orders takes 4.66% longer with legacy input and 3.36% longer with typed
input, against baseline spreads of 1.25% and 0.51%. All five pairs show the slowdown. The profiles
do not establish its cause.

### 2026-12-21: Rejected replay timestamp reuse

Reusing the next row's timestamp from the boundary check saves one iterator lookup per row.
The 20,000-event single-stream quote and trade replay takes 3.00% less time (95% bootstrap interval
for the change [-3.68%, -2.32%]). None of the eight canonical `run_preloaded` cases shows a clear gain.
The 95% t interval for `load_build_run/scheduled_market_orders_typed` allows a 5.16% slowdown.
The trial therefore fails to rule out a 5% regression. Standard and high-precision result exports
match the baseline byte for byte.

This local comparison uses separate clean standard-precision `bench-lto` builds against
`49ee84602151ce9576b2536649e7d5b9cf4a8a65` on a Threadripper 9980X with Linux 7.0.0-44-generic
and Rust 1.100.1. Each run uses CPU 36 with the `powersave` governor and ASLR enabled.
The 12 [fresh-copy blocks](../../../docs/developer_guide/benchmarking.md#compare-fresh-executable-copies)
use a 1-second warm-up, a 2-second measurement target, and 15 samples per case and copy.
Across 50,000 whole-block bootstrap resamples, the identical-copy change for single-stream replay
is -0.32% (95% CI [-1.78%, +0.96%], observed range [-6.34%, +3.22%]).

### 2026-12-21: L1 book level replacement

The [August trial](#2026-08-29-rejected-same-price-l1-node-reuse) predates the change to idle bar execution.
In the canonical replay-only workload, the matching engine now applies only the last nonzero synthetic trade
from each bar to the L1 book. A trade at the close repeats the price of the preceding quote.
In the 10,000-row fixture, 10,231 of 20,000 updates (51.16%) repeat the previous price.
Applying all four bar legs gives 3,168 repeats in 50,000 updates (6.34%).

`BookLadder::replace_l1` updates a single order with a matching ID in one lookup, even when the price changes.
It keeps the B-tree entry in place when the ladder has one level and its side, raw price, and precision match.

In `gprofng` profiles of preloaded legacy replay (`--profile-time 10`), the inclusive share of whole-process CPU
samples in `BookLadder::replace_l1` falls from 12.87% to 7.78%.

The 20,000-event quote and trade replay changes prices on every update. The 1,000 L2 delta events
carry 1,500 deltas and bypass L1 replacement.

| Workload                | Baseline | Candidate |     Time change (95% CI) |   A/A change (95% CI) |       A/A range |
| ----------------------- | -------: | --------: | -----------------------: | --------------------: | --------------: |
| Preloaded legacy replay | 7.489 ms |  6.543 ms | -12.21% [-13.30, -11.11] | -0.54% [-1.49, +0.47] |  [-4.04, +5.10] |
| Preloaded typed replay  | 7.901 ms |  6.922 ms | -12.66% [-13.74, -11.69] | -1.03% [-2.91, +0.92] |  [-9.24, +9.18] |
| Quote and trade replay  | 8.269 ms |  7.481 ms |   -9.74% [-10.92, -8.57] | -0.32% [-1.88, +1.46] | [-5.09, +10.18] |
| L2 delta events         | 0.395 ms |  0.391 ms |    -1.62% [-2.69, -0.61] | -0.69% [-2.35, +1.00] |  [-7.79, +6.15] |

Times are medians of Criterion run medians, pooling both baseline copies. Changes and ranges use percentages.
The [fresh-copy comparison](../../../docs/developer_guide/benchmarking.md#compare-fresh-executable-copies)
balances all six run orders over 18 blocks. Changes use geometric means of the per-block ratios,
with 20,000 whole-block resamples for the 95% confidence intervals.

Across 36 calibration blocks, substituting a third baseline copy for the candidate yields
-0.34% [-1.08, +0.41] for quote and trade replay and -0.63% [-1.61, +0.34] for L2 delta events.
The quote and trade replay gain clears this variation. The L2 result remains inconclusive.

- **Build.** Rust 1.100.1, standard precision, separate clean `bench-lto` builds. The baseline is
  `a2bbcd2ab093d7fb3ddcb0de09e5b43d36304e78`.
- **Host.** Shared Ryzen 9 7950X running Linux 6.8.0-155-generic with the `powersave` governor.
  Each benchmark process runs on CPU 30 with ASLR disabled.
- **Verification.** In each precision mode, baseline and candidate engine smoke checks produce byte-identical
  [result and reference exports](../../../docs/developer_guide/benchmarking.md#canonical-backtest-workloads)
  for 13 workloads. Integration checks also match exactly for all eight canonical pairs per precision.

| Executable identity | Baseline                                                           | Candidate                                                          |
| ------------------- | ------------------------------------------------------------------ | ------------------------------------------------------------------ |
| Engine SHA-256      | `db4afb891ac20ec36fadd88aba78c4df0761c14bd5f3d62d61b730dcf56e566b` | `b8f69b29355ed7b4f3ce09ac5ed608ce178bd64f5fadb739bf7782da7a1e378b` |
| Engine ELF build ID | `d79511f3d29e3f6f13a3898f4a4ff9099b4437bc`                         | `08372f73d754cedfdf1bd207e81eb4e962dae00a`                         |

Build the [engine benchmark](#reproduce-the-matrix) for both versions. From the repository root, set
`COPY` to each fresh executable and `RUN_DIR` to a separate results directory for each run.

```bash
cases='^backtest_engine/(canonical/run_preloaded/replay_only(_typed)?|run/market_data_replay/20000|data_routes/l2_deltas/1000)$'
TEST_DATA_ROOT_PATH="$PWD" CRITERION_HOME="$RUN_DIR" RAYON_NUM_THREADS=1 \
    taskset -c 30 setarch "$(uname -m)" -R "$COPY" --bench --noplot \
    --warm-up-time 0.18 --measurement-time 0.50 --sample-size 20 --nresamples 3000 "$cases"
```

### 2026-12-23: Replay heap and matching engine trials

#### Rejected replay heap update

The candidate updates the earliest stream in place with `BinaryHeap::peek_mut`. In 12 blocks, preloaded
typed replay takes 3.29% longer. Preloaded legacy replay takes 4.38% longer even though its single stream
bypasses the heap update. The comparison cannot isolate the cause of the slowdown.

#### Matching engine cleanup

Preloaded passive limit orders with legacy input take 5.97% less time in an independent 12-block comparison
(14.687 ms to 13.811 ms), confirming the 5.47% reduction in the first six blocks.

Resting orders keep the matching engine active even when it has no order state to purge. Before and after
matching, the engine skips five cleanup passes when all their collections are empty. In `gprofng` profiles
of this workload, cleanup drops from 8.47% to 1.57% of `BacktestEngine::run` CPU time.

Substituting a third baseline copy for the candidate shows no clear change for passive limit orders.
Preloaded legacy replay without orders bypasses cleanup. Its first two comparisons cannot rule out a
5% slowdown. Three identical copies also show a shift on this short workload that disappears on repeat.
A separate 24-block comparison with the candidate narrows the interval to [-2.50%, +2.39%].

#### Comparison method and controls

A change qualifies only if its gain exceeds measurement noise and the control intervals exclude a 5% slowdown.
The table shows percentage changes for preloaded canonical workloads. A/A compares identical baseline copies.

| Trial          | Workload       | Blocks |  Time change (95% CI) |    A/A change (95% CI) |        A/A range |
| -------------- | -------------- | -----: | --------------------: | ---------------------: | ---------------: |
| Heap           | Typed replay   |      6 | +1.31% [-1.78, +4.54] | -6.39% [-13.21, +0.22] |  [-20.86, +6.82] |
| Heap           | Typed replay   |     12 | +3.29% [+1.40, +5.36] |  +0.17% [-1.42, +1.84] |   [-4.33, +5.08] |
| Heap           | Legacy replay  |     12 | +4.38% [+2.15, +6.73] |  +0.63% [-1.24, +2.68] |   [-5.22, +8.40] |
| Cleanup        | Legacy passive |      6 | -5.47% [-6.68, -4.57] |  -0.86% [-1.74, +0.07] |   [-2.61, +0.77] |
| Cleanup        | Legacy passive |     12 | -5.97% [-6.86, -5.21] |  -0.83% [-2.34, +0.65] |   [-6.17, +3.62] |
| Third baseline | Legacy passive |     12 | +0.83% [-0.54, +2.30] |  -0.52% [-1.88, +1.04] |   [-4.08, +6.14] |
| Cleanup        | Legacy replay  |      6 | +1.68% [-1.83, +5.19] |  -1.17% [-5.86, +3.78] |  [-10.45, +9.48] |
| Cleanup        | Legacy replay  |     12 | +2.29% [-1.02, +5.47] |  -1.06% [-4.12, +2.43] |  [-9.91, +13.21] |
| Third baseline | Legacy replay  |     12 | +3.00% [+0.22, +6.23] |  -0.77% [-2.98, +1.64] |   [-6.06, +5.98] |
| Baseline rerun | Legacy replay  |     12 | -0.21% [-1.40, +1.05] |  -1.64% [-5.02, +1.64] |  [-10.13, +4.89] |
| Cleanup        | Legacy replay  |     24 | +0.00% [-2.50, +2.39] |  -1.08% [-4.68, +2.11] | [-26.52, +11.40] |

- **Build.** Separate clean standard-precision `bench-lto` builds use Rust 1.100.1 and baseline
  `b9aa9d4189f33046856e0f1c6d46c8cbdce05870`.
- **Host.** Both local comparisons run on CPU 36 of a Threadripper 9980X with Linux 7.0.0-44-generic,
  the `powersave` governor, and ASLR enabled.
- **Timing.** The [fresh-copy blocks](../../../docs/developer_guide/benchmarking.md#compare-fresh-executable-copies)
  balance all six run orders. Each copy uses a 1-second warm-up, a 2-second measurement target, and 15 samples
  per case. Times use geometric means of Criterion medians, pooling both baseline copies. Intervals use
  50,000 whole-block resamples.
- **Verification.** Canonical result and reference exports match the baseline byte for byte within each
  precision mode.

| Engine build            | SHA-256                                                            | ELF build ID                               |
| ----------------------- | ------------------------------------------------------------------ | ------------------------------------------ |
| Baseline                | `55fc14cfd957d5a9ed09149de1deab43b7463fda2adc942b3dc6b94300f62902` | `bbdda51aea7648f3f868965ced750d3c3cbce8ff` |
| Heap update             | `6b6ff02aad8559a17ca75dd586e8dc1709727bd9c4bf7e807557799539cb5c73` | `1d68bab4a29f650cbf5a2701e9c1827ff11d1dcc` |
| Matching engine cleanup | `550c2fd78e19193c09256b9a41e86bc570141be25a403a837697cdeaf3d723fe` | `b67db8ae1a0e7901c8c2427ef57dccb963dab46a` |

### 2026-12-28: Simulated L1 queue updates

`BacktestEngine::run` takes 2.92% less time in `canonical/run_preloaded/passive_limit_orders_typed`
(15.275 ms to 14.829 ms). The 95% t interval across six link layouts is [-4.27%, -1.54%].
Two identical baseline copies differ by +0.47% [-0.51%, +1.45%].

When the best bid falls or the best ask rises, the matching engine updates tracked queue positions in place.
These price moves and trades through pending levels resolve queue snapshots in insertion order without
copying the pending collection. In `gprofng` profiles of typed passive orders, the share of
`BacktestEngine::run` CPU time in `adjust_l1_queue_on_price_move` falls from 18.58% to 16.72%.

In the [December 16 trial](#2026-12-16-rejected-replay-optimizations), high-precision replay without orders
took longer for reasons the profiles could not establish. This trial shares one cache borrow per nonempty
scan of tracked or pending orders and checks replay across link layouts.
The 95% t intervals across layouts exclude a 5% slowdown in preloaded high-precision replay with both
legacy inputs (-0.02% [-2.55%, +2.57%]) and typed inputs (+1.32% [-0.88%, +3.56%]).
Standard-precision typed replay changes by -2.16% [-5.62%, +1.43%]. All three intervals include zero.

Each layout uses 12 [fresh-copy blocks](../../../docs/developer_guide/benchmarking.md#compare-fresh-executable-copies).
The table shows percentage changes for typed passive orders and 95% bootstrap intervals from 50,000
whole-block resamples per layout. A/A compares the baseline copies. The placebo replaces the candidate
with a third baseline copy.

| Link layout       |  Time change (95% CI) |   A/A change (95% CI) |       A/A range |
| ----------------- | --------------------: | --------------------: | --------------: |
| Default           | -1.61% [-2.79, -0.57] | -0.20% [-1.02, +0.80] |  [-2.13, +4.22] |
| 19                | -2.53% [-3.87, -1.12] | +1.41% [-0.04, +2.93] |  [-3.46, +6.85] |
| 73                | -2.49% [-4.40, -0.64] | -0.31% [-2.45, +1.61] |  [-8.63, +3.74] |
| 157               | -2.91% [-4.10, -1.78] | +1.83% [-0.25, +3.76] |  [-5.82, +7.10] |
| 241               | -5.40% [-7.39, -3.30] | -0.32% [-2.37, +2.38] | [-4.79, +11.67] |
| 401               | -2.51% [-4.41, -0.26] | +0.41% [-1.30, +2.25] |  [-3.53, +5.77] |
| Default (placebo) | -0.02% [-1.80, +1.76] | -0.50% [-1.77, +0.73] |  [-3.82, +2.20] |

- **Build.** Rust 1.100.1 builds baseline `1f4e20a45939f56f0a3f42a7aa43b4cb6a00606a` and the same
  revision with the queue changes in separate clean `bench-lto` targets. LLD shuffles `.text*` for each seed.
- **Host.** A shared Threadripper 9980X runs Linux 7.0.0-56-generic with `powersave` and ASLR enabled.
  Standard-precision passive orders use CPU 36. Replay uses CPU 60 for standard precision and 52 for high precision.
- **Timing.** Criterion uses 12 samples with a 150 ms warm-up and 350 ms measurement target for passive orders.
  Replay uses 750 ms and 900 ms, respectively. Times use geometric means of run medians, pooling both baselines.
- **Host load.** The 33 of 72 passive blocks without observed compiler or Cargo activity lack balanced run orders.
  Weighting layouts equally gives a time change of -2.51% [-4.60%, -0.37%] for this subset.
- **Verification.** Canonical result and reference exports match the baseline byte for byte in each precision mode.

| Default layout           | SHA-256                                                            | ELF build ID                               |
| ------------------------ | ------------------------------------------------------------------ | ------------------------------------------ |
| Standard baseline        | `30d2303d41fe8bf6ca1d972af0f77f649a54b8434e9ab947126b0ff50a215dd3` | `cb21c31b2a06c31b452cd376a51f83e42ae3ac71` |
| Standard candidate       | `4703295d343eba10fdb3a54f4732e9b11170655c239b2f64d9c78d5377f328a6` | `abcaf568df1e81f27ba162d249425d20be7e850a` |
| High-precision baseline  | `8e22275a2c8c62aadbb12dfdd1277daf3db0a8fb7146928dbce3dc6e3926cd97` | `34418d1bcf2a3004981fb57f26f7498676934c72` |
| High-precision candidate | `35bb3d37bdeed49cc62d60874aef6c818686dda37cefbc80bf3c7e41d944dac8` | `60202ecf0007dd549a2eff5fb49f637adbc71cb3` |

### 2027-01-02: L2 depth level reuse

Applying a 10-level `OrderBookDepth` snapshot to an L2 book that already holds 10 levels per side takes
43% to 48% less time. Standard precision falls from 1.62 us to 0.88 us.

The [December 16 trials](#2026-12-16-rejected-replay-optimizations) also reused order maps but slowed
delta processing. This form moves old `BookLevel` values into the new ladders and cuts a 10-level refresh
from 42 heap allocations to 2.

- **Deltas**: Snapshots that reuse levels insert them through a separate function. `BookLadder::add`, `OrderBook::add`,
  `OrderBook::delete`, `apply_deltas`, and `apply_delta_inner` compile to the same instructions as the baseline in
  all three builds.
- **Limits**: Reuse applies to L2 books when each side of the snapshot has at most 10 entries, including padding, and
  no more entries than that side of the book has levels.
- **Memory**: Before the new ladders allocate, the book clears each order map that it can reuse and trims it to the
  capacity that a new map allocates for its first order. It frees the old bid tree and any unused bid levels before
  the new ask ladder allocates. A row that repeats an order ID goes through `BookLadder::add`, which can allocate, so
  the book first frees the remaining old levels of that side.
- **Measured heap**: Across 2,592 snapshot transitions per build, retained heap matches the baseline. Peak heap grows by
  at most 1,336 bytes in standard precision and 1,952 bytes in both high-precision builds. With `defi`, 40,000 random
  snapshots that mix price precisions and repeat raw prices stay within the same limits.

A rejected form shared one generic insertion function between snapshots and deltas. It slowed mixed deltas with
`defi` by 1.45% [+0.70%, +2.21%], although Callgrind counted 0.09% fewer instructions for them.

Changes in elapsed time, with 95% t intervals across link layouts (`-` marks unmeasured cells):

| Workload                     |                 Standard |           High precision | High precision and `defi` |
| ---------------------------- | -----------------------: | -----------------------: | ------------------------: |
| 10-level refresh             | -45.47% [-45.96, -44.98] | -47.53% [-47.79, -47.26] |  -43.21% [-44.43, -41.96] |
| 10-level refresh with deltas | -34.45% [-35.89, -32.98] | -35.50% [-36.21, -34.79] |  -32.65% [-33.34, -31.95] |
| First snapshot               |    -0.20% [-1.13, +0.75] |    +0.99% [-0.54, +2.55] |     -0.02% [-1.42, +1.40] |
| 64-level refresh             |    +0.10% [-0.35, +0.55] |    -1.71% [-2.16, -1.26] |     -1.02% [-2.95, +0.95] |
| L1 refresh                   |    -0.00% [-1.80, +1.83] |    -0.14% [-1.27, +1.01] |     +1.57% [+0.78, +2.37] |
| L2 deltas, growing book      |    +0.03% [-0.38, +0.44] |    -0.28% [-0.99, +0.44] |     +0.02% [-0.27, +0.31] |
| L2 deltas, mixed actions     |    +0.09% [-0.35, +0.52] |    +0.16% [-0.38, +0.70] |     +0.47% [-0.08, +1.02] |
| Read 128 levels              |    +1.05% [-0.62, +2.75] |    +0.85% [-0.51, +2.24] |     -0.62% [-1.93, +0.70] |
| `DataEngine` JSON snapshots  |                        - |                        - |  -12.73% [-13.18, -12.28] |
| `DataEngine` JSON deltas     |                        - |                        - |     -0.75% [-2.60, +1.14] |

The A/A intervals include zero for every result in the table. The row for `DataEngine` JSON deltas shows a repeat,
because the A/A interval of the first run excluded zero (-0.33% [-0.55%, -0.11%]). That run gave -0.67%
[-1.46%, +0.12%].

**Accepted slowdown**: L1 refreshes are slower with `defi`, by 1.57% [+0.78%, +2.37%] in the table and by 0.97%
[+0.29%, +1.66%] in a repeat. That is 3 to 4 ns per snapshot, against about 780 ns saved per 10-level L2 refresh.
Standard and high precision show no confirmed slowdown. Callgrind counts 0.4% to 0.9% more instructions for an L1
refresh across the three builds.

Few callers take this path. The matching engine converts a depth snapshot to a quote for an L1 book, which leaves
managed `L1_MBP` depth subscriptions, direct Rust and Python calls, and the C function `orderbook_apply_depth`.
This list comes from reading the call sites, not from usage data.

- **Build**: Rust 1.101.0 builds the baseline `cbefa655c1d4982a6ec69b9a1127022ec00ba305` and the same revision with
  this change as `bench-lto`. L1 refreshes, mixed deltas, and 128-level reads use 12 link layouts, and the other
  rows use six. LLD shuffles `.text*` for all but one layout.
- **Host**: A shared Ryzen 9 7950X runs Linux 6.8.0-163-generic with `powersave` and ASLR enabled.
  Each process runs on CPU 30.
- **Timing**: Each layout uses six blocks of [fresh executable copies](../../../docs/developer_guide/benchmarking.md#compare-fresh-executable-copies),
  summarized by the geometric mean of the block ratios. The `DataEngine` rows are the `engine/json` cases of
  `DataEngine external ingress/OrderBookDepth` and `DataEngine external ingress/OrderBookDeltas` in
  `crates/data/benches/engine.rs`. The other rows use a standalone program, kept outside the repository, that
  replays fixed updates through the public `OrderBook` methods.
- **Verification**: Book state matches the baseline after each of 120,000 random updates in each build.

### 2027-01-02: First-order replacement without hashing

Replaying Deribit L2 deltas, 94% of them updates, takes 15% to 17% less time. Standard precision falls from 62 ns to
53 ns per delta.

For a nonzero size, `BookLevel::update` overwrites the first order in place when its ID matches, instead of hashing the
ID to find it. L2 levels normally hold one order, so this covers most L2 size updates.

Changes in elapsed time, with 95% t intervals across link layouts:

| Workload                          |                 Standard |           High precision | High precision and `defi` |
| --------------------------------- | -----------------------: | -----------------------: | ------------------------: |
| L2 deltas, Deribit replay         | -15.17% [-15.83, -14.50] | -17.07% [-17.68, -16.44] |  -15.04% [-16.18, -13.89] |
| L2 deltas, mixed actions          |    -2.60% [-3.53, -1.65] |    -3.69% [-4.59, -2.78] |     -3.29% [-3.90, -2.69] |
| L3 deltas, NASDAQ replay          |    -0.15% [-0.88, +0.57] |    -0.66% [-1.60, +0.29] |     -0.39% [-1.26, +0.48] |
| L3 cancel and add, 10-order queue |    +0.02% [-0.47, +0.51] |    +0.24% [-0.78, +1.27] |     -0.36% [-1.30, +0.59] |
| L1 quote                          |    -0.02% [-0.64, +0.60] |    -1.28% [-3.73, +1.23] |     -0.72% [-4.60, +3.32] |
| L1 trade                          |    -0.95% [-3.22, +1.37] |    -0.33% [-5.05, +4.63] |     -1.51% [-4.11, +1.16] |
| L1 refresh                        |    +0.17% [-1.89, +2.28] |    -0.45% [-3.25, +2.43] |     +0.51% [-1.09, +2.15] |
| 10-level refresh                  |    -1.00% [-2.04, +0.05] |    +0.53% [-0.57, +1.64] |     -0.07% [-1.17, +1.03] |

The mixed-actions row shows a repeat with 24 blocks per build and a third baseline copy, because identical copies
varied by more than the gain in single blocks. The first run gave -2.59%, -4.08%, and -2.32%. Ranges cover single blocks:

| Comparison of identical baseline copies |              Standard |        High precision | High precision and `defi` |
| --------------------------------------- | --------------------: | --------------------: | ------------------------: |
| Deribit replay, A/A change              | -0.01% [-0.43, +0.42] | +0.11% [-0.15, +0.38] |     +0.06% [-0.50, +0.62] |
| Deribit replay, A/A range               |      -1.07% to +2.29% |      -0.41% to +1.21% |          -2.80% to +1.13% |
| Mixed actions, A/A change               | +0.06% [-0.68, +0.81] | -0.32% [-1.53, +0.91] |     +0.21% [-0.91, +1.34] |
| Mixed actions, A/A range                |      -2.98% to +3.10% |      -4.59% to +4.14% |          -2.52% to +5.62% |
| Mixed actions, third copy change        | -0.11% [-0.54, +0.33] | -0.01% [-0.98, +0.97] |     +0.70% [-0.40, +1.81] |
| Mixed actions, third copy range         |      -2.39% to +2.36% |      -5.39% to +6.15% |          -3.64% to +9.37% |

- **Timing checks**: The A/A intervals include zero for every workload. The widest is [-13.07%, +6.84%], for L1 trades
  with `defi`. The highest upper bound for the change is 4.63%, for L1 trades in high precision.
- **Profiling**: On the first 400,000 Deribit deltas in standard precision, Callgrind counts 21% fewer instructions per
  delta, and DHAT counts the same number of heap allocations as the baseline.
- **Inputs**: The replays apply the first 2,000,000 deltas of `tardis_BTC-PERPETUAL.DERIBIT_2020-04-01_deltas.parquet`
  and all 1,779,561 deltas of `itch_AAPL.XNAS_2019-01-30_deltas.parquet` from `test_data/large`.
- **Method**: A standalone program, kept outside the repository, replays the inputs through the public `OrderBook`
  methods. The build profile and host match the [L2 depth level reuse](#2027-01-02-l2-depth-level-reuse) entry, and the
  baseline includes that change. Each result uses six link layouts and averages the log ratios across
  them. Each layout has three blocks of fresh executable copies, or four in the repeat.
- **Verification**: Book state matches the baseline every 997 deltas on both replays in each build.

## v1.231.0 and v2 comparison

The 2026-08-27 comparison used the Python
[`benchmark-backtest-versions.py`](../../../scripts/benchmark-backtest-versions.py) driver to run
the released v1.231.0 Cython engine and the v2 Rust/PyO3 engine at revision
`908c571caec0af086c1d1a8edbcf7bcbb07d6621`. The raw
[`v1-v2-results.json`](v1-v2-results.json) record contains every elapsed sample, the full workload
matrix, full runtime identities once per version, per-sample identity digests, host state,
fingerprints, medians, spreads, ratios, and gaps.

### Runtime identity

| Item               | v1 Cython                                                          | v2 Rust/PyO3                                                       |
| ------------------ | ------------------------------------------------------------------ | ------------------------------------------------------------------ |
| Package            | `1.231.0`                                                          | `2.0.0rc4`                                                         |
| Source revision    | `27a8e54e7ac3c57d6cbf8891f0283dfbaee97317`                         | `908c571caec0af086c1d1a8edbcf7bcbb07d6621`                         |
| Wheel SHA-256      | `687fe654278de95b788d352272c3970adc33bdd8936da50f96d63d748c205fae` | `894dc4e2d60d9672dcfb6d61d58877324caf14466dc0d560545fb69525888a9f` |
| Extension SHA-256  | `bfda18b09cc5bf4a6cf83249d3552a2f767bf47774341525f14193986fc308b5` | `93e2b5034a251a4069f9109c789602dba41424a12b7248435d60852a5379c681` |
| Python             | `3.12.3`                                                           | `3.12.3`                                                           |
| Precision          | High precision                                                     | High precision                                                     |
| Engine module      | `nautilus_trader.backtest.engine`                                  | `nautilus_trader.backtest`                                         |
| Embedded revision  | Not available                                                      | Matches the requested v2 source revision                           |
| Install provenance | Loaded extension byte-matches the wheel member and records its URL | Loaded extension byte-matches the wheel member and records its URL |

The measured driver SHA-256 was
`b3636a7b1ff8a121580495c7c8da2eb61f7ae8d3ea95b5c49c9589f2aa5818a9`. The checked-in result file
still has SHA-256 `4ff2ae000c93333f70d0769f90ce0323710dd7ac7b389e7f21e28cdd183fac45`.

### Measurement method

The matrix covers 16 cases across quote and trade replay, bars, L2 deltas, depth snapshots,
multiple instruments and streams, market and passive orders, cancellation, GTD expiry, and order
type triggers. `run_preloaded` times only `BacktestEngine.run()` after setup and data loading.
`load_build_run` includes fixture generation, engine construction, data registration, and `run()`.

Each of five interleaved sessions gave every case one warmup and one timed sample. Sessions
alternated v1/v2 execution order and rotated or reversed case order. Before the matrix, the driver
checked the complete wheel, extension, source, and runtime identity. Source identity included the
revision and content hashes for staged diffs, unstaged diffs, and untracked files. After every timed
sample, the worker repeated that proof, checked its canonical digest against the initial identity,
and verified the complete event, order, position, and account fingerprint. All 320 timed iterations
matched across versions.

The tables report the median of five session samples. Spread is
`(maximum - minimum) / median`; rows with a wide spread need more samples before they support a
close comparison.

The host had an AMD Ryzen Threadripper 9980X with 64 cores and 128 threads, Linux
7.0.0-28-generic, and the `performance` governor. The benchmark process ran with ASLR disabled. The
load averages were 1.81, 6.14, and 9.37 before the run and 4.12, 5.40, and 8.11 after it. The
coordinator and both measured environments ran Python 3.12.3.

### Preloaded `run()` results

Lower is better. A negative gap means v2 was faster.

| Scenario                     | v1 median  | v1 spread | v2 median  | v2 spread | v2/v1  | v2 gap |
| ---------------------------- | ---------: | --------: | ---------: | --------: | -----: | -----: |
| `quote_trade_replay_small`   |   1.708 ms |     13.3% |   0.358 ms |     36.9% | 0.209x | -79.1% |
| `quote_trade_replay_medium`  |  10.863 ms |     14.7% |   2.443 ms |     21.7% | 0.225x | -77.5% |
| `quote_trade_replay_multi`   |  11.108 ms |     13.8% |   2.728 ms |     10.7% | 0.246x | -75.4% |
| `bar_last_replay`            |  18.116 ms |     13.6% |   3.329 ms |     21.1% | 0.184x | -81.6% |
| `bar_bid_ask_strategy`       |  21.442 ms |     14.6% |   3.019 ms |     35.0% | 0.141x | -85.9% |
| `l2_deltas_queue_passive`    |   9.700 ms |      7.3% |   2.234 ms |     29.9% | 0.230x | -77.0% |
| `depth10_liquidity_market`   | 192.918 ms |     13.0% |  18.106 ms |     16.0% | 0.094x | -90.6% |
| `alternating_market_small`   |  11.948 ms |     24.1% |   0.907 ms |     31.1% | 0.076x | -92.4% |
| `alternating_market_medium`  |  42.676 ms |     14.2% |   3.605 ms |     48.9% | 0.084x | -91.6% |
| `alternating_market_large`   | 179.753 ms |      7.7% |  12.921 ms |     16.2% | 0.072x | -92.8% |
| `accumulating_market_small`  |  23.002 ms |     11.1% |   6.552 ms |     18.8% | 0.285x | -71.5% |
| `accumulating_market_medium` |  86.222 ms |     10.6% |  50.856 ms |     11.4% | 0.590x | -41.0% |
| `accumulating_market_large`  | 363.737 ms |     14.9% | 596.268 ms |      7.0% | 1.639x | +63.9% |
| `passive_cancel`             |  18.658 ms |     10.1% |   4.898 ms |     12.1% | 0.263x | -73.7% |
| `gtd_expiry`                 |  19.632 ms |     14.6% |   4.976 ms |      9.0% | 0.253x | -74.7% |
| `order_type_trigger_sweep`   |  11.138 ms |     16.9% |   4.612 ms |      8.1% | 0.414x | -58.6% |

### Full load, setup, and run results

| Scenario                     | v1 median  | v1 spread | v2 median  | v2 spread | v2/v1  | v2 gap |
| ---------------------------- | ---------: | --------: | ---------: | --------: | -----: | -----: |
| `quote_trade_replay_small`   |   4.064 ms |     21.2% |   3.090 ms |     15.1% | 0.760x | -24.0% |
| `quote_trade_replay_medium`  |  26.984 ms |     13.2% |  12.023 ms |    272.9% | 0.446x | -55.4% |
| `quote_trade_replay_multi`   |  26.778 ms |     15.5% |  12.011 ms |      7.6% | 0.449x | -55.1% |
| `bar_last_replay`            |  31.159 ms |      5.1% |  10.085 ms |      9.0% | 0.324x | -67.6% |
| `bar_bid_ask_strategy`       |  47.413 ms |      9.7% |  16.262 ms |    124.5% | 0.343x | -65.7% |
| `l2_deltas_queue_passive`    |  23.576 ms |     16.3% |  10.802 ms |     16.9% | 0.458x | -54.2% |
| `depth10_liquidity_market`   | 391.817 ms |     13.0% | 121.995 ms |     13.1% | 0.311x | -68.9% |
| `alternating_market_small`   |  13.514 ms |     10.7% |   3.937 ms |     43.5% | 0.291x | -70.9% |
| `alternating_market_medium`  |  49.978 ms |      9.1% |   9.595 ms |     18.7% | 0.192x | -80.8% |
| `alternating_market_large`   | 210.688 ms |      7.4% |  31.740 ms |     18.7% | 0.151x | -84.9% |
| `accumulating_market_small`  |  25.806 ms |     18.9% |   9.449 ms |     17.6% | 0.366x | -63.4% |
| `accumulating_market_medium` |  94.710 ms |     11.4% |  56.087 ms |     15.0% | 0.592x | -40.8% |
| `accumulating_market_large`  | 393.466 ms |     10.9% | 596.190 ms |      6.1% | 1.515x | +51.5% |
| `passive_cancel`             |  35.270 ms |      7.7% |  15.667 ms |     18.0% | 0.444x | -55.6% |
| `gtd_expiry`                 |  36.109 ms |     11.6% |  15.364 ms |     11.9% | 0.425x | -57.5% |
| `order_type_trigger_sweep`   |  22.527 ms |     12.7% |  11.520 ms |     10.3% | 0.511x | -48.9% |

V2 was faster in 30 of the 32 boundary and scenario combinations. Both slower rows are the same
4,000-fill accumulating-position case. V2 was slower in every session for that case: the preloaded
gap ranged from 52.6% to 68.8%, and the full-path gap ranged from 47.3% to 60.5%. The 250-fill and
1,000-fill variants remained faster in v2, which places the observed crossover between 1,000 and
4,000 accumulated fills. Eight rows had a spread above 25.0%; the widest was 272.9% for the v2
full-path quote-and-trade medium case. Four samples ranged from 11.648 to 12.656 ms, while one was
44.461 ms. Its 0.446x median ratio does not support a close comparison; use the raw samples for one.

### Accumulating-position profile

Both slower rows use the same 4,000-fill workload. A native Criterion mirror profiled the preloaded
engine path. A separate Python profile covered fixture generation, engine construction, data
registration, `run()`, and the untimed fingerprint check. The native benchmark executable used the
standard `bench` profile with full debug information and had SHA-256
`c483f46b083b7fc2bba51e5ee0d4988dc66857b2ef75bb5ee0bf8043b6c42447`.

#### Preloaded native profile

GNU `gprofng` 2.42 collected one-millisecond samples from
`backtest_engine/position_history/accumulating_market_orders/4000`, with a 25-second collection
ceiling, a 15-second Criterion profile interval, descendant following disabled, and loaded-object
metadata enabled. The experiment recorded 12.589 seconds of CPU samples over 12.609 seconds. It
attributed 8.059 seconds exclusive, or 64.0%, to full `Position` cloning. `Cache::position_owned`
accounted for 4.073 seconds inclusive, or 32.4%. `Cache::update_position` accounted for 4.494
seconds inclusive, or 35.7%. `ExecutionEngine::update_position` accounted for 5.943 seconds
inclusive, or 47.2%.
`BacktestEngine::run` accounted for 11.781 seconds inclusive, or 93.6%.

GNU `gprofng` 2.42 warned that the collection interval changed from 1,000 microseconds to zero at
process exit and that the data may be unreliable. The near-complete CPU sample duration and the
concentrated call paths make the profile useful for attribution, but not for elapsed-time claims.
The same warning left a Python-hosted profile with negligible CPU coverage, so its percentages were
discarded.

#### Full-path Python profile

Python's deterministic profiler measured one warmup and 20 fingerprinted `load_build_run`
iterations of `accumulating_market_large`. The driver first proved the v2 wheel, source commit,
version, PyO3 backend, and runtime identity, then required that identity digest for the profiled
worker. The profile has SHA-256
`ebafc46de8b29bf83a5435e7844f5cb9acff942a62579978098a8befc2a5d638`. The identity digest was
`sha256:e4cdc9e2d20be719289b6c9caa76fc9341c7cf8d857c5bfb9b07aa15bd350f40`. Every profile iteration
recorded the same full identity as the elapsed run and produced the same semantic fingerprint.
Across 21 runs including warmup, `BacktestEngine.run()` ranked first among timed workload operations
at 15.279 seconds cumulative. Fixture generation accounted for 0.597 seconds, and engine
construction and data registration accounted for 0.115 seconds. The fingerprint projection and
validation consumed 2.108 seconds after the elapsed interval. The complete identity proof consumed
16.519 seconds after the timed samples and is not an engine hotspot. Instrumentation overhead means
these durations are not comparable to the wall-clock table; their ranking shows that the full
boundary remains dominated by `run()`.

The wall-clock tables above remain the performance evidence. Together, the profiles identify
position ownership and cloning as the first target for a separate optimization pass. No production
behavior changed during this profiling pass.

## Account history retention

The 2026-11-14 comparison uses existing hourly account-event purging with a 60-minute lookback,
without production changes. Orders, positions, and market data remain retained, so reducing
account-event history does not produce the same reduction in total process memory.

Production source is commit `b9e6f468f8dc35088a06742aadb1866e9c274328`, with the added
`tests/account_retention.rs` workload, SHA-256
`0298e4f3b2b7e5b73a5240db00b17a8b9bc3669f706884c0db367dd27d90d30a`. The measured executable has
SHA-256 `34f46c756af0b430426ae8587153ca41230cc60e661cfcb550d84c76ec5a2b52`.

### Workload and collection

`tests/integration/account_retention.rs` runs a margin account with 1,000,000 USDT, market buys at 100 USDT,
market sells at 102 USDT, quantity 1, and a 0.1% fee on each fill. Day indices congruent to 1 modulo
3 stay flat. Other days submit 100 or 1,000 round trips, beginning at 00:01 UTC at one fill per
second. Each day also has opening and closing quotes. Every round trip earns exactly 1.798 USDT
after 0.202 USDT commission.

No latency model is configured, so simulated command latency is zero.

Each row uses three fresh processes per configuration and collection mode. Configuration order
alternates between full/purged, purged/full, and full/purged. All 72 processes produce the same
financial fingerprint for their workload, covering balances, commissions, PnL, order and position
counts, daily snapshots, return series, and backtest statistics. Full history remains the default;
the comparison changes only the purge interval and lookback.

- **Peak RSS**: Linux `VmHWM` after `BacktestEngine::run()`, including fixture construction, engine
  setup, replay, and end-of-run analysis. Collection precedes test verification and teardown.
- **Elapsed time**: `BacktestEngine::run()` only, including end-of-run analysis, in separate
  processes that do not read RSS. Setup, test verification, and teardown stay outside this interval.
- **Environment**: AMD Ryzen 9 7950X, Linux 6.8.0-149-generic, rustc 1.100.0
  (`0ef1bc386`, 2026-11-09), standard precision, and `bench-lto` with fat LTO and one code generation
  unit. Recorded controls: `powersave` governor and enabled ASLR. Collection runs without concurrent
  builds. These are local configuration comparisons, not fixed-host throughput baselines.

### Memory and retained events

Values show median peak RSS with the observed [minimum, maximum] in MiB. Event counts are retained
account events at the end of the run, not the largest count between purges.

| Days | Round trips per active day | Fills  | Events: full/purged | Full RSS, MiB           | Purged RSS, MiB         |
| ---- | -------------------------- | ------ | ------------------- | ----------------------- | ----------------------- |
| 2    | 100                        | 200    | 201 / 1             | 14.72 [14.54, 14.92]    | 14.59 [14.57, 14.66]    |
| 2    | 1,000                      | 2,000  | 2,001 / 1           | 32.91 [32.67, 33.04]    | 32.18 [32.05, 32.40]    |
| 7    | 100                        | 1,000  | 1,001 / 1           | 24.02 [23.92, 24.09]    | 23.57 [23.45, 23.64]    |
| 7    | 1,000                      | 10,000 | 10,001 / 1          | 92.34 [92.18, 92.48]    | 88.26 [88.23, 88.36]    |
| 30   | 100                        | 4,000  | 4,001 / 1           | 48.26 [48.09, 48.31]    | 46.38 [46.36, 46.50]    |
| 30   | 1,000                      | 40,000 | 40,001 / 1          | 325.35 [325.21, 325.46] | 307.75 [294.30, 308.53] |

The largest case reduces median peak RSS by 17.59 MiB (5.4%). Its purged samples span 14.23 MiB,
but every purged sample is below every full-history sample. The full and purged ranges overlap in
the smallest case. These results do not establish a general memory reduction for other fill rates,
lookbacks, data layouts, or allocators.

### Separately collected elapsed time

Values show median seconds with the observed [minimum, maximum]. These short local samples do
not establish a throughput improvement.

| Days | Round trips per active day | Full run, seconds          | Purged run, seconds        |
| ---- | -------------------------- | -------------------------- | -------------------------- |
| 2    | 100                        | 0.00589 [0.00585, 0.00597] | 0.00596 [0.00541, 0.00602] |
| 2    | 1,000                      | 0.04859 [0.04781, 0.04951] | 0.04898 [0.04813, 0.04900] |
| 7    | 100                        | 0.02625 [0.02570, 0.02655] | 0.02555 [0.02528, 0.02555] |
| 7    | 1,000                      | 0.22728 [0.22529, 0.22829] | 0.22562 [0.22270, 0.22684] |
| 30   | 100                        | 0.09392 [0.09223, 0.09466] | 0.09332 [0.09268, 0.09523] |
| 30   | 1,000                      | 0.92866 [0.92790, 0.94389] | 0.90494 [0.89870, 0.90969] |

### Retention and report contract

The [account history retention guide](../../../docs/concepts/backtesting/accounts-and-margin.md#account-history-retention)
defines the contract, including the limits of report-backed Python tearsheets.

- **Rust tests**: Default retention and zero-, 60-, 1,440-, and 10,000-minute lookbacks at hourly
  cadence preserve exact single- and multi-currency balances, account and position commissions,
  per-position realized PnL, daily equity through flat periods, and return-source selection. Separate
  full/purged cases verify overnight unrealized equity and daily returns. Standard and high-precision
  tests pass. Rust statistics retain position-return fallback when snapshots cannot supply returns.
- **Python report tests**: Every column of the retained rows matches the full-history report for
  single- and multi-currency cash and margin accounts. Cutoff cases verify removal at or before the
  cutoff, latest-event preservation, and full reports when the lookback covers the run.

### Reproduce on Linux

Run from the repository root. The ignored measurement test prints one JSON object per process.
`peak_rss_kib` is populated only in memory mode, and `run_elapsed_secs` only in time mode. Compare
the `fingerprint` field across configurations and modes for each duration and fill density.

```bash
(
    set -e
    retention_dir=$(mktemp -d)
    CARGO_BUILD_JOBS=8 cargo test --locked --profile bench-lto -p nautilus-backtest \
        --test integration --no-run --message-format=json > "$retention_dir/build.jsonl"
    retention_binary=$(python3 - "$retention_dir/build.jsonl" <<'PY'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as source:
    for line in source:
        item = json.loads(line)
        if item.get("target", {}).get("name") == "integration" and item.get("executable"):
            print(item["executable"])
            break
PY
    )
    for mode in time memory; do
        for days in 2 7 30; do
            for pairs in 100 1000; do
                for round in 1 2 3; do
                    order="full purged"
                    if [ "$round" = 2 ]; then order="purged full"; fi
                    for policy in $order; do
                        (
                            unset RETENTION_MEMORY RETENTION_LOOKBACK_MINS
                            if [ "$mode" = memory ]; then export RETENTION_MEMORY=1; fi
                            if [ "$policy" = purged ]; then export RETENTION_LOOKBACK_MINS=60; fi
                            RETENTION_DAYS=$days RETENTION_PAIRS=$pairs "$retention_binary" \
                                --ignored --exact account_retention::measure_account_retention --nocapture
                        ) > "$retention_dir/$mode-$days-$pairs-$round-$policy.log"
                    done
                done
            done
        done
    done
    printf 'Samples: %s\n' "$retention_dir"
)
```

## HEDGING position updates

The 2026-11-16 round measures `Portfolio::update_position` as HEDGING positions accumulate on one
instrument. It retains cached sort keys in `Cache` position queries that return more than 32
positions.

### Workload and collection

The `portfolio/update_position` matrix in
[`crates/portfolio/benches/portfolio.rs`](../../portfolio/benches/portfolio.rs) holds 10, 100, or
1,000 positions on one instrument in one margin account, either all open or all closed. In each
cycle, one probe position opens, reduces, and closes. Each case times only the `update_position`
call for one event kind. Cache updates, the probe purge, and the account-event purge stay outside
the timed interval. Before timing, each position set checks exact net position, unrealized and
realized PnL, maintenance margin, balance, and last account state over two probe cycles.

- **Environment**: AMD Ryzen 9 7950X, Linux 6.8.0-149-generic, rustc 1.100.0
  (`0ef1bc386`, 2026-11-09), standard precision, the default empty `nautilus-portfolio` feature
  set, and `bench-lto`. Recorded controls: `powersave` governor, per-process ASLR disablement, and
  an unpinned benchmark thread, without concurrent builds. These are local comparisons, not
  fixed-host baselines.
- **Sampling**: Three sessions per executable in the order baseline, candidate, candidate,
  baseline, baseline, candidate. Each session uses an isolated Criterion home, a 1-second warm-up,
  a 3-second measurement target, and 30 samples. Tables report the median of the three session
  medians. Spread is `(maximum - minimum) / median`.
- **Noise band**: Queries that return 32 or fewer positions run unchanged code. Rows with that
  shape differed between the two executables by -4.4% to +3.0%, so a change inside that range is
  no measurable change.

| Item                | Baseline                                                           | Candidate                                                          |
| ------------------- | ------------------------------------------------------------------ | ------------------------------------------------------------------ |
| Repository revision | `12982032fb970cabc085f00169c720792c3edecf` plus the benchmark      | Baseline plus the retained patch                                   |
| Executable SHA-256  | `725c94b1fb433ebd235a471ab47be8558b226679a54c59cb8969d918a64ef9ac` | `b9d281ad4d66e32fc4e6c39e32d797e196c1093a10d3d4e62905ae2371b7bccc` |
| ELF build ID        | `2229d135806e92deba9f37e158cd7c60010c8784`                         | `7cc8a9d71b02b08b5eee6888a2ae770dd58444ec`                         |

### Profile

A one-millisecond `gprofng` profile of the baseline `change/open_positions/1000` case captured
2.033 seconds of CPU samples. The profile also samples fixture construction, the open and close
probe events, and the purges, so the shares locate work and do not isolate the timed event.

- **Open positions**: Of all samples, `update_position` accounted for 87.1% inclusive,
  `Cache::get_positions_for_ids` for 54.0%, its sort by `PositionId` for 49.6%, and
  `query_positions_in_bucket` for 13.4%.
- **Closed positions**: In the `change/closed_positions/1000` case, `calculate_realized_pnl`
  accounted for 87.5% of all samples inclusive and `get_positions_for_ids` for 63.2%.

In this benchmark, each probe event runs four sorted position queries for the instrument: three
over open positions for net position, unrealized PnL, and margin, and one over all positions for
realized PnL. The sort read each position's ID again on every comparison.

### Retained change

`Cache::get_positions_for_ids` sorts with cached keys when a query returns more than 32 positions,
as `get_orders_for_ids` does. The returned order does not change.

Lower is better. Rows show the `change` event; `open` and `close` rows moved within 0.6
percentage points of them. Session spread was at most 1.0% in every row.

| Positions | Count | Baseline median | Candidate median | Change  |
| --------- | ----: | --------------: | ---------------: | ------: |
| Open      |    10 |        4.795 us |         4.757 us |  -0.80% |
| Open      |   100 |       37.586 us |        35.047 us |  -6.76% |
| Open      | 1,000 |      474.889 us |       377.791 us | -20.45% |
| Closed    |    10 |        2.237 us |         2.228 us |  -0.42% |
| Closed    |   100 |        8.533 us |         7.818 us |  -8.37% |
| Closed    | 1,000 |       98.050 us |        73.378 us | -25.16% |

The 10-position rows are inside the noise band. The 100-position and 1,000-position rows clear it.

Supporting checks used the same production patch and alternating session orders:

- **Cutoff**: A scratch matrix at 33, 48, and 64 positions measured the candidate 1.7% to 4.7%
  faster in all 18 rows. No regression appeared just above 32 positions.
- **Other callers**: The existing portfolio query benchmarks at 100 positions measured the
  candidate 1.0% to 7.1% faster.
- **Canonical timing**: Preloaded `run()` measured -1.33% for bar EMA cross and +0.28% for replay
  only, neither separated from its baseline range. Scheduled market orders first read +3.19% over
  three sessions per executable. Six further sessions per executable measured +0.78% with
  overlapping ranges, so the first read did not reproduce. The canonical workloads use NETTING, so
  their position queries stay at or below 32 entries.
- **Canonical correctness**: The canonical correctness test passed with every fingerprint
  unchanged.
- **HEDGING end to end**: A scratch patch, not retained, set the engine `position_history` venue
  to HEDGING so that each of 250 or 1,000 market orders opens a position. Preloaded `run()`
  improved from 25.074 ms to 22.689 ms (-9.51%) and from 413.235 ms to 339.749 ms (-17.78%), with
  spreads at or below 0.37%. Both executables exported byte-identical canonical results.

### Next lead

A profile of the candidate on the same cases attributes 43.8% (open) and 54.5% (closed) of samples
to `get_positions_for_ids`, and 17.5% and 21.3% to `query_positions_in_bucket`. The four sorted
queries per event remain, and three of them return the same open positions. Profile the committed
baseline again before selecting a candidate for them.

### Reproduce

Check the exact outcomes, then run one session of the matrix:

```bash
CARGO_BUILD_JOBS=16 cargo bench --locked -p nautilus-portfolio \
    --bench portfolio -- update_position --test

CARGO_BUILD_JOBS=16 setarch "$(uname -m)" -R \
    cargo bench --locked -p nautilus-portfolio --profile bench-lto \
    --bench portfolio -- update_position \
    --warm-up-time 1 --measurement-time 3 --sample-size 30 --noplot
```

## CI policy

Keep the canonical Rust workloads in the existing nightly Criterion run. The
[pinned `codspeed-criterion-compat` 5.0.1 limitations](https://github.com/CodSpeedHQ/codspeed-rust/blob/v5.0.1/crates/criterion_compat/README.md#not-supported)
list `iter_custom` as unsupported, but this matrix needs `iter_custom` to return only the preloaded
`run()` duration while constructing a fresh engine for every iteration. CodSpeed's
[instrument documentation](https://codspeed.io/docs/instruments) also distinguishes its
single-run, hardware-agnostic simulation from wall-clock measurements on CodSpeed-managed
bare-metal runners. Neither mode reproduces this fixed-machine absolute baseline.

`nautilus-backtest` and its registered `engine` benchmark already run through the nightly
Criterion workflow, so no registration change is required. Nightly uses the default non-LTO
`bench` profile with full debug information; its timings are not comparable to the fixed-host
`bench-lto` table. The canonical preflight checks every fingerprint during benchmark registration,
and the integration test enforces them in the normal test lane. A mismatch also aborts the backtest
benchmark binary, but the existing crate loop does not reliably propagate an intermediate crate
failure after a later crate succeeds. Treat nightly as a measurement run rather than the semantic
gate. This benchmark matrix does not change that failure policy, and pull-request gating remains
deferred. Reconsider CodSpeed only if its Criterion compatibility supports the required timing
boundary and the project chooses its managed hardware for the authoritative baseline.

## Deferred scope

The canonical matrix and the version comparison do not measure peak RSS, broad catalog or streaming
workloads, multiple venues, or pull-request gating. The `performance`-governor baseline still has
eight rows with spread above 25%. Establish lower-noise repeatability for those rows before using
these numbers as release or pull-request gates.
