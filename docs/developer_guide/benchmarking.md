# Benchmarking

Use this guide to write, run, and profile NautilusTrader benchmarks. It contains benchmark layout,
examples, local commands, and the measurement procedure for published results.

For benchmark scope, evidence requirements, and CI policy, see
[`/BENCHMARKING.md`](https://github.com/nautechsystems/nautilus_trader/blob/develop/BENCHMARKING.md) at the repository root.

---

## Tooling overview

Select a tool based on the work and result:

| Tool                                                      | What it measures                          | Use it for                                                |
| --------------------------------------------------------- | ----------------------------------------- | --------------------------------------------------------- |
| [Criterion](https://docs.rs/criterion/latest/criterion/)  | Wall-clock time with confidence intervals | Operations above roughly 100 ns and elapsed time          |
| [iai](https://docs.rs/iai/latest/iai/)                    | Retired CPU instructions under Cachegrind | Small, deterministic operations and change detection      |
| [CodSpeed](https://codspeed.io/docs/instruments/cpu)      | Simulated CPU cost and cache behavior     | Stable pull request comparisons of deterministic CPU work |
| [flamegraph](https://github.com/flamegraph-rs/flamegraph) | Sampled call-stack profile                | Locating work inside a representative slow path           |

Criterion reports user-visible elapsed time. iai produces stable counts for the same binary,
toolchain, and inputs without requiring host noise controls. Compare iai results only under the
same code generation assumptions, and use Criterion when elapsed time is the required result.

---

## Directory layout

Each crate keeps its benchmarks in a local `benches/` folder:

```text
crates/<crate_name>/
└── benches/
    ├── foo_criterion.rs
    └── foo_iai.rs
```

Register each benchmark explicitly in the crate's `Cargo.toml` so
`cargo bench` discovers it:

```toml
[[bench]]
name = "foo_criterion"
path = "benches/foo_criterion.rs"
harness = false

[[bench]]
name = "foo_iai"
path = "benches/foo_iai.rs"
harness = false
```

To use the nightly CI performance workflow, register the benchmark. If `CI_BENCH_CRATES` does not include its
crate, add the crate in the workspace `Makefile`. Add a deterministic Criterion target to
`CODSPEED_BENCH_TARGETS` when CPU simulation preserves what the benchmark intends to measure. Do not add iai,
Criterion's `iter_custom` or `with_filter` APIs, OS-dependent work, or concurrent wall-clock benchmarks to the
CodSpeed subset.

---

## Writing Criterion benchmarks

- **Setup**: Put all work that stays the same between iterations in the surrounding code or
  `iter_batched_ref`'s setup closure, outside the body passed to `iter`.
- **Inputs**: Wrap inputs in `black_box` so the optimizer cannot fold them away.
- **Mutating benchmarks**: Use `iter_batched_ref` to exclude input `Drop` from the timed region.
  Otherwise, dropping large owned structures dominates the measurement.
- **Throughput**: Add `Throughput::Elements(n)` to size-parameterized groups so Criterion reports
  per-element throughput.
- **Intent**: Comment on what the benchmark measures (the hot path, worst case, or cache-cold case)
  so readers understand what a regression would mean.

```rust
use std::hint::black_box;

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};

const SIZES: &[usize] = &[10, 100, 1_000];

fn bench_my_op(c: &mut Criterion) {
    let mut group = c.benchmark_group("module/my_op");

    for &n in SIZES {
        group.throughput(Throughput::Elements(n as u64));
        group.bench_with_input(BenchmarkId::from_parameter(n), &n, |b, &n| {
            b.iter_batched_ref(
                || populate(n),
                |state| state.run(black_box(n)),
                BatchSize::SmallInput,
            );
        });
    }

    group.finish();
}

criterion_group!(benches, bench_my_op);
criterion_main!(benches);
```

---

## Writing iai benchmarks

`iai` requires functions that take no parameters. Use it for small, pure operations so the measured
instruction count stays focused on the intended work.

```rust
use std::hint::black_box;

fn bench_add() -> i64 {
    let a = black_box(123);
    let b = black_box(456);
    a + b
}

iai::main!(bench_add);
```

Allocations, randomness, and system calls add their own instructions to the result. Keep variable
setup outside the measured function and compare counts produced by the same toolchain and target.

---

## Running benches locally

| Goal                               | Command                                                               |
| ---------------------------------- | --------------------------------------------------------------------- |
| All benches in one crate           | `cargo bench -p nautilus-execution`                                   |
| One core bench module              | `cargo bench -p nautilus-execution --bench matching`                  |
| One engine bench module            | `cargo bench -p nautilus-execution --bench matching_engine`           |
| One core benchmark name pattern    | `cargo bench -p nautilus-execution --bench matching -- iterate`       |
| One engine benchmark name pattern  | `cargo bench -p nautilus-execution --bench matching_engine -- submit` |
| Quick smoke run (low sample count) | `cargo bench ... -- --quick`                                          |
| All nightly registered benches     | `make cargo-ci-benches`                                               |
| Build the CodSpeed subset          | `make cargo-codspeed-build`                                           |
| Check the built CodSpeed subset    | `make cargo-codspeed-run`                                             |

Install Gnuplot for Criterion HTML reports. The workspace disables Criterion's default
features, including the Plotters fallback. With plotting enabled, open
`target/criterion/report/index.html` under the default target directory. The report includes
per-bench violin plots, confidence intervals, and comparisons against the previous run's saved baseline.

Run iai on Linux with Valgrind and `setarch` installed. The host must allow iai to run `setarch -R`.
`make cargo-ci-benches` enables the Cachegrind counters that iai reads. For an individual target,
enable cache simulation explicitly.

```bash
VALGRIND_OPTS="${VALGRIND_OPTS:+$VALGRIND_OPTS }--cachegrind:cache-sim=yes" \
    cargo bench --locked -p nautilus-model --bench book_iai
```

`make install-tools` installs the pinned `cargo-codspeed` version. A local CodSpeed run checks that
the selected benchmark targets build and register, but it does not upload measurements. The
`codspeed-benchmarks` job in `.github/workflows/performance.yml` measures and uploads the results.

### Canonical backtest workloads

The canonical backtest cases use the first 10,000 rows of the checked-in
`test_data/btc-perp-20211231-20220201_1m.csv` file. A shared fixture drives replay-only, scheduled
market-order, passive limit-order, and bar-EMA scenarios. The correctness test and both timed paths
use the same fixture loader and comparison rules:

- **Numerical outputs**: General, return, and PnL statistics, return-series values, and
  `realized_return` on positions and position snapshots compare within the tolerances below.
- **Exact state**: All other values must match exactly. Prices, quantities, money, fees, account
  state, identifiers, and timestamps remain exact, as do statistic names, field presence, null
  values, and record structure and ordering.

Finite numerical outputs use an absolute tolerance of `1e-12` in the output's units and a relative
tolerance of `1e-12`:

```text
abs(actual - expected) <= max(1e-12, 1e-12 * max(abs(actual), abs(expected)))
```

The absolute bound matches the reference precision used by the skewness and kurtosis tests and
handles values near zero. The relative bound scales that rounding budget to larger metrics.
NaN matches only NaN, infinities must have the same sign, and signed zeros compare equal.

The checks exclude the full `CanonicalBacktestResult` digest, which hashes exact canonical bytes.
Comparisons between legacy and typed input, and between preloaded and freshly loaded runs,
remain exact within one environment. Both precision modes produce the same trading-state fingerprint,
but some numerical values differ beyond the tolerances, so each mode has its own reference files.

Run the semantic check first:

```bash
CARGO_BUILD_JOBS=16 cargo test --locked -p nautilus-backtest \
    --test integration canonical_backtest_workloads::
```

To export candidate references, prefix that command with
`NAUTILUS_BENCH_RESULT_DIR="$PWD/target/canonical-results/standard"`. Each case writes its full
`<case>.json` and `<case>.reference.json` before reference verification, so a reference mismatch
leaves the candidate files available. Repeat with `--features high-precision` and output directory
`$PWD/target/canonical-results/high`.
For intentional changes to expected behavior, review each legacy `<scenario>.reference.json` and
copy it to `crates/backtest/test_data/canonical/<precision>/<scenario>.json`, where `<precision>`
is `standard` or `high`.

Then run Criterion in test mode to confirm that every affected benchmark case executes without
collecting samples:

```bash
CARGO_BUILD_JOBS=16 cargo bench --locked -p nautilus-backtest \
    --bench engine -- canonical --test
```

The `run_preloaded` cases load the CSV and build the engine outside the returned `iter_custom`
duration. The `load_build_run` cases include CSV loading, engine setup, data registration, and
`BacktestEngine::run`. Both exclude result projection and reference verification from the
reported duration, while still checking the result after every measured iteration.

See [`crates/backtest/benches/BENCHMARKS.md`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/backtest/benches/BENCHMARKS.md) for the
published baseline, measurement record, and current profile target.

The [v2 migration guide](https://github.com/nautechsystems/nautilus_trader/blob/develop/MIGRATION_V2.md#compare-backtest-performance) contains the
cross-version backtest comparison procedure.

---

## Measure Criterion for publication

Use the `bench-lto` profile for Criterion results that will be reported or published. The profile
inherits from `release`, preserves full debug symbols, enables fat LTO, and uses one code generation
unit. The default `bench` profile keeps full debug symbols without LTO and is better suited to local
iteration.

1. Quiesce the machine. On Linux, set the CPU governor to `performance` when you administer the
   host and can restore its prior state:

   ```bash
   sudo cpupower frequency-set -g performance
   ```

1. On Linux, disable ASLR for the benchmark process and run the selected benchmark with
   `bench-lto`:

   ```bash
   setarch "$(uname -m)" -R cargo bench --profile bench-lto -p <crate> --bench <name>
   ```

1. Run multiple full sessions and report whether each case uses its best or median result.

1. Record the CPU model, kernel or operating system, Rust toolchain, and build profile with the
   results:

   ```text
   Hardware: <CPU model>, <kernel or operating system>
   Toolchain: <rustc version>
   Profile: bench-lto (release + lto = "fat" + codegen-units = 1, debug = full)
   ```

For deeper analysis, control hyper-threading and dynamic frequency scaling in firmware. Published
results must record those controls when they differ from the normal host state.

iai counts instructions under Cachegrind and disables ASLR itself. For a fixed instruction path,
host scheduling and clock frequency affect elapsed time but leave the instruction count unchanged.
Run iai without the host quiescence and frequency controls used for Criterion timings.

### Compare fresh executable copies

Byte-identical executables can give consistently different timings. Repeating the same pair can
preserve that difference even when Criterion reports narrow confidence intervals for each run.

In a local diagnostic, one copy of `TradeBatch::decode/msgpack/1000` ran slower in all six pairs
despite alternating the run order. The median paired increase in elapsed time was 12.09%. Both copies
had the same SHA-256 hash and ran on the same core of a shared AMD Ryzen 9 7950X. The host ran Linux 6.8
with ASLR enabled and the `powersave` governor. The build used Rust 1.100.1, `bench-lto`, and the
`sbe` and `high-precision` features. Reloading executable pages changed timings on this host, but
the underlying mechanism remains uncertain. Measure the variation for each workload.

Use incremental builds and quick relinks that reuse artifacts in a shared target directory only to
select candidates. To decide whether to keep an optimization, use the machine controls above and
compare clean builds in blocks of three runs.

1. Build each revision from scratch in a separate, empty Cargo target directory. Match the toolchain,
   features, benchmark source, and `bench-lto` profile. Add `--no-run` to the `cargo bench` command
   above and use the executable path Cargo prints. The example uses `-p nautilus-serialization`
   and `--bench serialization_comparison`. Its trade batch cases require `--features sbe`.
1. For each block, create two fresh copies of the baseline executable (A and B) and one of the candidate (C).
   Randomize creation order and verify each copy against its build's hash. Hard links share the
   same file and cannot serve as independent copies. Use the same filesystem for all runs. Keep
   executable paths equal in byte length and do the same for results paths. Different argument
   and environment lengths can shift the initial stack.
1. Run at least six blocks. Shuffle the six possible run orders and use each once per six blocks.
   Run each copy once with the same inputs and Criterion settings. Pass `--bench` to collect timings.
   Without it, Criterion runs in test mode.

   To run the example case on Linux, set `CPU` to the same logical CPU for all runs. Set `COPY`
   to the executable path and `RUN_DIR` to a separate results directory for each run.

   ```bash
   CRITERION_HOME="$RUN_DIR" taskset -c "$CPU" setarch "$(uname -m)" -R "$COPY" \
       --bench '^TradeBatch::decode/msgpack/1000$'
   ```

   For an optimization comparison, widen the filter to include a case that bypasses the changed code.

1. Verify that the workload produces the expected results. For each case, read `median.point_estimate`
   from `$RUN_DIR/<case>/new/estimates.json`. For this example, `<case>` is `TradeBatch__decode/msgpack/1000`.
1. Use each run's median elapsed time to calculate two ratios per block. `B / A` measures variation
   without a code change (an A/A comparison). `C / sqrt(A * B)` compares the candidate with the
   geometric mean of both baselines.
1. For each ratio, calculate the percentage change across blocks as `100 * (geometric mean - 1)`.
   Resample whole blocks with replacement, keeping the block count fixed. Recompute both changes
   for each resample. Use the 2.5th and 97.5th percentiles of each change for its 95% bootstrap
   confidence interval. Report both estimates and intervals, the block and resample counts, and
   the range of `B / A` across blocks.

Evaluate each case separately. Treat the result as inconclusive if the candidate interval includes
zero or the A/A interval excludes zero. The latter signals possible bias in the procedure.

With few blocks, intervals can understate uncertainty. If identical copies show differences as large
as the apparent change, extend the comparison to at least 12 blocks. In that case, also repeat the
procedure with a third baseline copy in place of C. Keep the result inconclusive until you can
distinguish the candidate's effect from the variation in these comparisons.

The comparison measures the two builds. Link layout can also affect elapsed time. If cases that
bypass the changed code show a similar shift, treat the cause as inconclusive. Use a profile or
iai instruction counts to check whether small effects match the expected change in work.
Investigate apparent regressions before discarding an optimization.

---

## Generating a flamegraph

`cargo-flamegraph` produces a sampled call-stack profile for one bench. Use it
when a benchmark regresses and the responsible inner call is unclear.

1. Install once per machine:

   ```bash
   cargo install flamegraph
   ```

2. Run a specific bench with the `bench` profile:

   ```bash
   cargo flamegraph --bench matching -p nautilus-common --profile bench
   ```

3. Open `flamegraph.svg` in a browser and zoom into hot paths.

### Linux

`perf` must be available. On Debian/Ubuntu:

```bash
sudo apt install linux-tools-common linux-tools-$(uname -r)
```

If `perf_event_paranoid` blocks the run:

```bash
sudo sh -c 'echo 1 > /proc/sys/kernel/perf_event_paranoid'
```

A value of `1` is usually enough. Set it back to `2` (default) afterwards
or persist via `/etc/sysctl.conf`.

### macOS

`DTrace` requires root, so `cargo flamegraph` must be run with `sudo`.

:::warning
Running with `sudo` creates files in `target/` owned by root, causing
permission errors with subsequent `cargo` commands. You may need to remove
root-owned files manually or run `sudo cargo clean`.
:::

```bash
sudo cargo flamegraph --bench matching -p nautilus-common --profile bench
```

The `bench` profile keeps full debug symbols, so flamegraphs render with
readable function names without bloating production binaries (which still
use `panic = "abort"` and are built via `[profile.release]`).

> **Note** Benchmark binaries are compiled with the custom `[profile.bench]`
> defined in the workspace `Cargo.toml`. That profile inherits from
> `release` and sets `debug = "full"`, preserving full optimization *and*
> debug symbols so tools like `cargo flamegraph` or `perf` produce
> human-readable stack traces.

---

## Templates

Starter files live in [`docs/dev_templates/`](https://github.com/nautechsystems/nautilus_trader/tree/develop/docs/dev_templates):

- **Criterion**: [`criterion_template.rs`](https://github.com/nautechsystems/nautilus_trader/blob/develop/docs/dev_templates/criterion_template.rs)
- **iai**: [`iai_template.rs`](https://github.com/nautechsystems/nautilus_trader/blob/develop/docs/dev_templates/iai_template.rs)

Copy the template into the target crate's `benches/`, adjust imports and
group names, register in `Cargo.toml`, and start measuring.
