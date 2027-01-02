# Testing

Automated tests serve as executable specifications for the trading platform. They document intended
behavior, support confident refactoring, and catch regressions before production. Tests also provide
examples of complex flows and rapid CI feedback so issues surface early.

The suite covers these categories:

- Unit tests
- Integration tests
- Acceptance tests
- Performance tests
- Property-based tests
- Fuzzing
- Memory leak tests

## Testing policy

Tests and runtime contracts form one design system. The
[Design by contract](rust.md#design-by-contract) ladder pushes invariants into the type
system where possible. The testing ladder below escalates the remaining unknowns through larger input spaces
and richer execution models. Each layer extends coverage to inputs or execution states the layer below cannot
reach.

Not every module requires every technique. Use this section to decide which layers apply
before adding tests or `debug_assert!` statements.

:::note

Generally avoid log captures as evidence of correctness or as synchronization signals. Assert on returned
values, emitted events, protocol traffic, or resulting state instead. Integration tests should usually avoid
asserting exact log wording. Capture logs when logging itself is the contract, such as ensuring sensitive
data is omitted, and prefer semantic checks over matching full messages.

:::

### High-value tests

Before adding a test, ask **what could go wrong that the existing tests would miss?** A high-value test
exposes a specific failure through an observable result. For a bug fix, check that the test fails for
the expected reason before the fix and passes afterward.

For example, a quote parser can swap the bid and ask sizes and still return a valid quote. Give the
bid a size of 3 and the ask a size of 7, then assert both values on the parsed quote. Equal sizes or a
check that parsing succeeded would miss the swap.

- Look for nearby tests first. Follow established patterns and reuse fixtures, builders, and test data
  where they fit. Keep the inputs that determine the outcome visible in the test.
- Extend an existing test if it already exercises the behavior. Parametrize it when only the inputs
  and expected results vary. Use a separate test when the setup or behavior differs materially.
- Derive expected values from the contract. Calling the production calculation to compute the expected
  result can reproduce the same bug on both sides of the assertion.

### Mechanism ladder

The [Rust guide](rust.md#design-by-contract) covers runtime contracts. The order of preference is:

1. The type system.
1. `check_*` from `nautilus_core::correctness` at API boundaries.
1. `debug_assert!` for internal invariants.
1. `assert!` for soundness-critical or always-on checks.

Test layers follow a parallel escalation. Start at the lowest layer that proves what matters. Climb only if
that layer stops detecting regressions or the input space grows beyond hand-picked cases.

| Layer                    | Trigger condition                                                               |
| ------------------------ | ------------------------------------------------------------------------------- |
| Unit test                | A single function or transition has a small, enumerable set of cases.           |
| Parametrized test        | The same shape repeats across discrete inputs (order side, status, instrument). |
| Property-based test      | An invariant must hold for a whole class of inputs the mind cannot enumerate.   |
| Integration test         | Multiple modules interact through a real (non-mocked) engine or runtime.        |
| Fuzz test                | Untrusted or adversarial bytes cross a parser, decoder, or wire-format handler. |
| Spec acceptance test     | Behavior depends on a live venue contract (see `spec_exec_testing.md`).         |
| Deterministic simulation | Correctness depends on task scheduling, timeouts, or wall-clock ordering.       |
| Formal verification      | A pure function has crisp invariants and a bounded input space worth a proof.   |

The formal verification rung is aspirational: no Kani or Prusti harness has landed in
the workspace. The row records the escalation condition for when a verifier is adopted,
not a current obligation.

### Projection rule

Module shape determines which layers pay off. Some modules do not need the full ladder. Apply the rule to each
module, not each crate. An adapter crate contains pure parsers and I/O-bound client loops. Each row applies to
a different part.

| Module shape                        | Layers that apply                             | Example                                |
| ----------------------------------- | --------------------------------------------- | -------------------------------------- |
| Pure function, crisp invariants     | Unit, parametrized, property, fuzz            | Reconciliation kernels, portfolio math |
| Pure function, no stated invariants | Unit, parametrized, property, fuzz            | Codecs, adapter parsers, formatters    |
| Stateful, synchronous               | Unit, parametrized, property over transitions | Cache, order book                      |
| Stateful, async                     | Unit, integration, deterministic simulation   | Live engine, execution manager         |
| I/O bound, venue contract           | Integration, spec acceptance, boundary fuzz   | Adapter client loops                   |

### When not to add coverage

- Add `debug_assert!` only where a test can reach it. Release builds strip the check, so an unexercised
  assertion has no signal. A targeted unit test counts as a harness. A proptest or fuzz harness amplifies the
  signal.
- Prefer a proptest over a hand-written edge-case test when the invariant spans a whole
  class of inputs. Targeted unit tests remain valid for known venue pathologies and as
  regression reproducers for shrunk counterexamples.
- Do not duplicate a live spec acceptance card as an integration test. Link to it instead.
- Do not pad coverage with tests that assert language or framework guarantees
  (`Option::is_some` after `Some(..)`, `Vec::len` after `push`).

### DST readiness

Deterministic simulation testing (DST) requires the runtime to be free of ambient
non-determinism. Before promoting a module to run under DST, verify the following:

- Time, task, runtime, and signal primitives route through `nautilus_common::live::dst`
  rather than `tokio` directly. Wall-clock reads go through the seam in
  `nautilus_core::time` rather than `SystemTime::now()` at call sites.
- State maps with ordering-dependent iteration use `IndexMap` or `IndexSet`, not the
  default hash collections.
- Every `tokio::select!` on a control-plane path sets `biased` so poll order is fixed.
- No calls to `Instant::now()`, `SystemTime::now()`, `tokio::signal::ctrl_c`,
  `std::thread::spawn`, or `tokio::task::spawn_blocking` escape the seam. Blocking-thread
  and OS-thread primitives break madsim determinism the same way an ambient clock read
  does.
- Replay-sensitive IDs (`trade_id`, `venue_order_id`) are pure functions of their inputs. See
  `crates/execution/src/reconciliation/ids.rs`. Ephemeral event UUIDs on other reconciliation paths do not
  need to be deterministic.

The `surface` probe in `crates/common/src/live/dst.rs` only pins the re-export shape. It does not check that
callers actually use the seam. Enforcement is by review. Run the audit whenever a new async module enters the
workspace or an existing module gains new control-plane scheduling.

## Behavior-driven development

Behavior-driven development (BDD) uses concrete examples to agree on required behavior before
implementing it. Gherkin expresses those examples in a readable form that binds to test code.
**Use Gherkin for policies spanning components with a few distinct outcomes** that reviewers need
to understand. A feature file explains the conditions under which the system makes a decision and
the outcome callers can observe. Step text binds to Rust at runtime, so each feature adds a layer
the compiler does not check. Keep calculations, detailed permutations, and wiring checks in Rust.

**BDD describes how behavior is specified; integration describes the components a test exercises.**
The startup reconciliation scenarios are integration tests written in Gherkin. They run the real
node, execution manager, cache, and portfolio with a scripted execution client. Gherkin does not add
a mandatory layer to the [testing policy](#testing-policy), and scripted venue responses do not
establish [live adapter acceptance](spec_exec_testing.md).

### Selecting rules and examples

Start from a documented contract, an agreed behavior change, or a confirmed defect. Use the code to
check how the behavior is implemented. If the intended rule and implementation disagree, resolve
that disagreement before treating the current result as the specification.

For each rule:

1. State the guarantee and its scope, including the configuration and inputs it depends on.
1. Identify inputs that produce meaningfully different outcomes, including failure and recovery.
1. Choose a concrete example for each distinction that a reader needs to understand the rule.
1. Identify the observation that proves each outcome and the smallest execution boundary that can
   produce it. Raise open behavior questions with the change or in an issue before encoding an expectation.

For example, the [reconciliation contract](../concepts/execution/reconciliation.md) requires an
unresolved in-scope position report to block actors and strategies from starting when reconciliation
is enabled. Priced recovery, missing-price failure, and disabled generation illustrate distinct
outcomes under that rule. Keep those distinctions visible in separate scenarios.

### Test ownership and overlap

**Give each concrete example a primary test.** Use Gherkin for representative behavior contracts and
focused Rust tests for detailed permutations or component interactions that need no separate
domain explanation. For startup reconciliation, a typical division is:

| Concern                                  | Primary coverage                | What it proves                                          |
| ---------------------------------------- | ------------------------------- | ------------------------------------------------------- |
| Recovered exposure before trading starts | Gherkin integration scenario    | Strategies observe recovered exposure at startup.       |
| Unrecoverable exposure blocks startup    | Gherkin integration scenario    | Startup fails before trading and cleans up connections. |
| Price precision and arithmetic bounds    | Rust unit or parametrized tests | Exact values hold across numeric boundaries.            |
| Client identity and report routing       | Rust integration tests          | Reports reach the correct account and execution client. |
| Task ordering and cancellation races     | Deterministic simulation tests  | Required outcomes hold across controlled schedules.     |

Overlapping production paths are expected. Retain tests at different boundaries when they prove
different properties: a reconciliation calculation and its visibility in a strategy callback need
different observations. A second full startup test with the same setup, action, and assertions
needs a distinct purpose.

#### Replacing an existing test

Before replacing an existing test with a Gherkin scenario:

- Compare inputs, assertions, entry points, lifecycle paths, and execution environments.
- Preserve unique checks for identity, precision, filtering, lifecycle, cleanup, and simulation.
- Confirm the replacement runs in the normal test selection and proves the same contract.

A scenario that requests stop from a strategy's start callback does not prove the node reaches
`Running`. Retain a test that checks that transition. Share fixture construction and scripted
clients; do not call an existing test function from a step definition or reproduce reconciliation
logic in the fixture.

### Writing Gherkin

Organize each feature around a coherent capability, such as startup reconciliation. Use the
following structure:

- **`Feature`** names the capability and explains why its behavior matters.
- **`Rule`**, where useful, groups examples of one guarantee or policy.
- **`Scenario`** names one observable behavior and provides the context needed to interpret it.
- **`Scenario Outline`** varies inputs for the same behavior, such as long and short exposure. Keep
  distinct policies in separate scenarios instead of combining them into one conditional matrix.

#### Context and outcomes

Write `Given` steps for initial conditions, `When` for the action, and `Then` for observable results.
Use domain terms such as position reports, recovered exposure, and strategy startup. Name a Rust
method or entry point when its public contract is the subject of the example; otherwise keep
construction and wiring details in the step definitions.

Use `Background` for a short, common starting context. Keep conditions that explain a scenario's
different result in that scenario. An explicit override, such as disabling startup reconciliation,
must remain visible. State rule-relevant configuration even when it matches the default. Include
units and exact financial values in examples. Keep scenarios focused enough that a reader can
explain the rule without reading the Rust steps.

**Identify when an outcome holds if ordering matters.** In the startup feature,
`the strategy observes a long position of 5.000 ETH at 2500.25 USDT when it starts` requires an
observation from the start callback. A final cache assertion cannot prove that ordering. Failure
scenarios must assert the relevant failure reason and prohibited effects, such as an actor or
strategy starting after reconciliation fails.

Use tags to select policies, such as `@recovery`. Normal test discovery must include the suite
without an opt-in filter.

### Rust steps and fixtures

#### Layout and reuse

Use the workspace `cucumber` development dependency for Rust Gherkin suites. Follow the live
crate's `tests/spec/main.rs` runner and `tests/spec/features/<capability>.feature` layout. These are
repository layout choices; the runner configures the feature path. When adding another capability,
give it its own `World` and runner test with an explicit feature path so suites do not consume each
other's features. Keep steps with their workflow, and split Rust modules when distinct workflows
need separate setup or observations.

- **Steps**: Reuse a step only when its words have the same meaning, setup, and assertion contract
  in both callers. Avoid broad patterns that match unrelated behaviors or select expected results
  from hidden state.
- **Fixtures**: Put construction shared by independent test targets in `tests/common/`, as with the
  [startup client fixture](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/tests/common/startup.rs). Keep fixtures used by only one
  suite local to it.
- **World**: Scope it to the workflow under test. Do not grow a shared `World` or a general fixture
  framework for hypothetical future features.

#### Step behavior

Step definitions translate domain inputs into production calls and compare observations with
explicit expectations. Use domain types or `Decimal` for financial values and assert the fields
that establish the contract, including identity where relevant. Script responses at the external
client boundary while keeping the behavior under test real. **Keep test controls in test code**:
do not add production flags, configuration, hooks, or accessors solely to drive a scenario.

#### Isolation and timing

Cucumber creates a fresh `World` for each scenario, but scenarios in a suite share a process and
runtime. Nextest's per-test process isolation does not separate them. State outside the `World`,
including callbacks and the thread-local message bus, needs explicit cleanup.

- Run suites using the live node's thread-local state sequentially on one runtime thread.
- Release clients, tasks, subscriptions, and shared state even after a failed step. Arrange cleanup
  so an assertion or timeout cannot bypass disposal.
- Record observations at the lifecycle boundary the contract names, such as a strategy's `on_start`.
  Requesting stop there can prevent entry into `Running`; choose a later observation when needed.
- Bound actions with timeouts and follow the [async waiting conventions](#waiting-for-asynchronous-effects)
  when waiting for effects. A normal timeout scenario does not establish deterministic-simulation coverage.

### Maintaining feature files

Update the rule, its examples, and the implementation together when required behavior changes.
Do not change an expected outcome to match a defect. Fix the defect in the same change; if that
is not possible, record it in an issue and add the regression example with the fix. A code refactor
that preserves behavior should usually require changes only to the Rust bindings or fixtures.
Add an example when it introduces a meaningful distinction; use focused parametrized or property
tests for additional combinations that illustrate the same rule.

#### Runner requirements

Run changed scenarios and affected existing tests. Use a standard Rust test harness with one
`#[tokio::test]` per suite so nextest discovers it. Follow the
[live runner](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/tests/spec/main.rs):

- Use `fail_on_skipped()` so unmatched steps fail.
- Assert that `execution_has_failed()` is false and at least one step passed. Failed assertions,
  ambiguous bindings, parse errors, and empty selections must fail the command.
- Parse Cucumber options separately from libtest arguments, using `CUCUMBER_FILTER_TAGS` for filtering.

For a new or changed runner, verify discovery, filtering, and scenario/step failure reporting.
Temporarily use a wrong expectation, an unmatched step, and an empty filter to confirm each exits
nonzero. Restore valid scenarios and filter settings afterward. Count scenarios from Cucumber's
summary; nextest reports each Gherkin suite as one test. See
[running the startup scenarios](#gherkin-reconciliation-scenarios) for commands and tag filtering.

The [Cucumber example-mapping guide](https://cucumber.io/docs/bdd/example-mapping/) describes how to
develop rules and examples. The [Gherkin reference](https://cucumber.io/docs/gherkin/reference/)
defines the syntax used here.

## Property-based testing

Property testing verifies that logic holds for *all* valid inputs, not just hand-picked examples.
We use [`proptest`](https://altsysrq.github.io/proptest-book/intro.html) in Rust to enforce invariants.

- **Use cases**: Core domain types (`Price`, `Quantity`, `UnixNanos`), accounting engines, matching engines, and state machines.
- **Example invariants**:
  - Round-trip serialization: `parse(to_string(value)) == value`
  - Inverse operations: `(A + B) - B == A`
  - Transitivity: `If A < B and B < C, then A < C`

## Fuzzing

Fuzzing introduces unstructured or malicious data to the system to verify it fails gracefully.

- **Use cases**: Network boundaries, exchange data parsers (JSON, FIX, WebSocket feeds), and complex state machines.
- **Goal**: The system returns a `Result::Err` and never panics, hangs, or leaks memory when encountering malformed data.

Adapter fuzz binaries are registered in each adapter package behind its `fuzz` feature. Run all
registered targets for one adapter from the repository root:

```bash
scripts/fuzz-adapter.sh derive
```

The workspace pins `libfuzzer-sys`, and `nautilus-live` owns the shared libFuzzer integration. A separate
`publish = false` package is reserved only for fuzz targets whose dependencies must not enter a published
adapter graph.
Lighter's git-pinned Pornin differential oracle is one such dependency.

When building or modifying core types, write property tests to cover the mathematical boundaries.

Performance tests help evolve performance-critical components.

Run tests with [pytest](https://docs.pytest.org), our primary test runner.
Use parametrized tests and fixtures (e.g., `@pytest.mark.parametrize`) to avoid repetitive code and improve clarity.

## Live callback soak tests

Before releasing runtime changes that affect live callback scheduling, fan-out, or storage, run a soak
test alongside the [deterministic callback tests](callback_dispatch.md#integration-requirements) and
[benchmarks](benchmarking.md).

1. Exercise each affected callback route on a live node for several hours. Use market data alone when
   it covers those routes. For execution callbacks, use scripted events or a sandbox execution client.
1. Repeat periods of steady traffic, high fan-out, and reduced load. Include nested publications
   that span multiple [drain passes](callback_dispatch.md#live-running-loops).
1. Sample [runner metrics](../concepts/live.md#rust-live-runner-metrics) at regular intervals. Record
   input rates, expected and completed callback deliveries, delivery latency, and resident memory.
1. After warm-up, compare periods with similar input rates and fan-out. Check whether channel queues
   drain after bursts and whether latency, memory use, and time per drain stabilize across cycles.
1. Stop the input and let pending work finish. Verify that completed deliveries match the expected count.
   Investigate discrepancies or sustained degradation before release.

The runner counts and times only drain passes at the start of a loop iteration that deliver callbacks
or return a dispatch error. Use `RunnerMetricsDelta` to compare successive snapshots.

- Divide `callback_drain_busy_ns` by `elapsed_ns` for the fraction of the interval spent in those passes.
- Divide `callback_drain_busy_ns` by `callback_drains` for the mean time per measured pass. A single
  pass can deliver many callbacks.

Skip each calculation when its denominator is zero.

## Running tests

CI runs `scripts/ci/check_test_network.py` through `make test-scripts` to flag direct network calls
with non-local literal addresses, explicit live-test switches, and fork-RPC options. It checks test
directories and Rust files from their named test module onward. Loopback addresses and reserved
fixture domains are allowed.

**Check limits**: This heuristic does not resolve variable destinations, follow calls into other
code, or enforce network isolation.

### Python tests

The Python test suite lives under `python/tests/` and tests the Rust-backed PyO3 package. It requires
a built extension module and uses the Python project under `python/`. From the repository root, run:

```bash
make pytest
```

The Makefile target isolates certain test modules in separate pytest processes to avoid
global Rust state conflicts. Use `make pytest` rather than invoking pytest directly.

`make pytest` runs tests in parallel with pytest-xdist, using one worker per CPU up to 32. Set
`PYTEST_XDIST_AUTO_NUM_WORKERS` to change the worker count, for example
`make pytest PYTEST_XDIST_AUTO_NUM_WORKERS=8`.

To select Python 3.15, [set `UV_PYTHON=3.15`](environment_setup.md#1-install-dependencies) before
running `make pytest`. The test target syncs development and test dependencies without the docs group.

Local `make pytest` runs use the debug extension from `make build-debug`. The `build` workflow tests
a `ci-pr-wheel` build for untrusted pull requests and a release wheel otherwise. Release builds
abort on panic. Do not probe Rust panic paths in process in `python/tests/` with
`pytest.raises(BaseException)` or similarly broad catches. Such tests can pass in a debug build
and abort the interpreter against a release wheel.

For abort-prone PyO3 or FFI methods, verify the Python signature and parameter names, or isolate the
call in a subprocess.

For the registered Rust benchmark set:

```bash
make cargo-ci-benches
```

No canonical Python performance suite is wired into CI. See the
[Benchmarking guide](benchmarking.md) for focused Criterion and iai commands, profiling, and
measurement policy. Run benchmarks separately from unit tests to avoid interference.

### Rust tests

Before running the full suite, [prepare the large test fixtures](test_datasets.md#dataset-categories).

```bash
make cargo-test
# or
cargo nextest run --workspace --features "$(bash scripts/cargo-features.bash)" --cargo-profile nextest --lib --tests
```

:::info
`cargo nextest` is the supported runner for the full Rust unit and integration suite. The suite
relies on per-test process isolation for process-global and thread-local state, including logging,
the message bus, and deterministic test state.

Plain `cargo test --workspace` runs a test binary's cases in a shared process, so it is not a
supported full-suite gate and is not guaranteed to pass. Plain `cargo test` remains appropriate for
doctests and focused tests known to work with the libtest runner.
:::

#### Gherkin reconciliation scenarios

The [startup feature](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/tests/spec/features/reconciliation_startup.feature)
exercises `start()` and `run()` with scripted venue responses. It checks what actors and strategies
observe when they start, and whether replay after a restart preserves the recovered state.

The [runtime feature](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/tests/spec/features/reconciliation_runtime.feature)
drives individual runtime checks through the execution manager and applies their events through
the execution engine. It checks the requests sent to scripted clients and the resulting order and
position state. The tests control when each check runs and advance the clock for in-flight retries.
Both features exercise the normal Tokio runtime. Deterministic simulation uses a separate test configuration.

Run both features and display their steps with Nextest.

```bash
CARGO_BUILD_JOBS=4 NEXTEST_TEST_THREADS=2 \
  cargo nextest run --locked -p nautilus-live --test spec --cargo-profile nextest \
  -E 'test(=reconciliation_startup) | test(=runtime::reconciliation_runtime)' --no-capture
```

To select startup recovery scenarios, use Cucumber's tag filter.

```bash
CUCUMBER_FILTER_TAGS='@recovery' CARGO_BUILD_JOBS=4 \
  cargo test --locked -p nautilus-live --test spec --profile nextest \
  reconciliation_startup -- --exact --nocapture
```

Each feature runs its scenarios sequentially on a single runtime thread. Most successful startup
scenarios request stop from the strategy's start callback. The late-report and restart replay
scenarios assert that the node reaches `Running`. The closing-fill replay scenario copies recovered
orders and position state from the first node into a fresh node before replaying the reports.
Both startup entry points use the live execution manager, cache, and portfolio.

A startup fixture guard disposes the live node when it leaves scope, including during panic unwinding.
The `spec` target also has a separate test for that disposal path. Failed assertions, missing or
ambiguous step bindings, and empty tag filters fail the feature.

#### Rust doctests

`cargo nextest` cannot execute doctests, so they run through a separate target:

```bash
make cargo-test-doc
# or
cargo test --doc --workspace --features "$(bash scripts/cargo-features.bash)" --profile nextest
```

Doc examples are a maintained test surface. The scheduled `nightly-tests` workflow runs this target
with Python 3.13, 3.14, and 3.15. See the [Rust guide](rust.md#doc-examples) for how to annotate a fence so
it compiles.

#### Testing with optional features

Use `EXTRA_FEATURES` to include optional features like `sbe` or `hypersync`:

```bash
# Test with SBE support
make cargo-test EXTRA_FEATURES="nautilus-common/sbe"

# Test with multiple features
make cargo-test EXTRA_FEATURES="nautilus-common/sbe hypersync"

# Legacy shorthand for hypersync
make cargo-test HYPERSYNC=true

# Run the serialization library tests with SBE as the only requested feature
CARGO_BUILD_JOBS=4 NEXTEST_TEST_THREADS=2 cargo nextest run --locked -p nautilus-serialization --lib --features sbe
```

`make cargo-test-crate-nautilus-serialization` runs the library tests with the feature list from
`scripts/crate-test-features.sh`. The target ignores `FEATURES`.

### IDE integration

- **PyCharm**: Right-click the tests folder or file -> "Run pytest".
- **VS Code**: Use the Python Test Explorer extension.

## Test style

### General

- Name test functions after what they exercise. You do not need to encode the expected assertions in the name.
- Add docstrings when they clarify setup, scenarios, or expectations.
- **Group assertions** when possible: perform all setup/act steps first, then assert
  together to avoid the act-assert-act smell.
- Use `unwrap`, `expect`, or direct `panic!`/`assert` calls inside tests. Clarity and conciseness matter more
  than defensive error handling here.
- For behavior tests, assert return values, state changes, or side effects rather than log messages.
  Log capture uses global state, depends on test execution order, and can break when wording changes.
- Capture logs only when logging itself is the contract, such as excluding secrets and preserving
  public diagnostic context. Serialize capture and join emitting tasks before releasing it.
  Assert the relevant records and secret absence; avoid whole-transcript assertions.

### Python tests (`python/tests/`)

Use **pytest-style free functions and fixtures**. Do not use test classes.

- Write each test as a standalone `def test_*()` function.
- Use `@pytest.fixture` for shared setup (instruments, engine instances, data).
  Prefer `yield` fixtures when teardown is needed (e.g., `engine.dispose()`).
- Use `@pytest.mark.parametrize` to cover multiple inputs without duplicating
  test bodies.
- Import model types from `nautilus_trader.model`, not from
  `nautilus_trader._libnautilus`.
- Test providers live in `python/tests/providers.py`. Use `TestInstrumentProvider`
  and `TestDataProvider` for common instruments and data.
- Mark tests that depend on unfinished features with
  `@pytest.mark.skip(reason="WIP: <description>")` rather than deleting them.

### Rust

For Rust-specific test conventions (module structure, `#[rstest]`, parameterization),
see the [Rust guide](rust.md#testing-conventions).

## Test reliability and runtime

Tests must pass in isolation, in any order, and under load. Fix intermittent failures at their source.
Longer sleeps, weaker assertions, and test retries can hide the same failure until it affects another PR.

- Isolate mutable state and clean up tasks and resources after each test. Let the OS assign a free port
  for a local server. Make random inputs reproducible so you can replay a failure.
- Investigate ordinary unit or integration tests that take more than five seconds. Check for unnecessary
  waits or repeated setup. Stress tests and live venue checks can legitimately take longer.

### Control time in tests

Choose the clock the code under test uses. Tokio time and the Nautilus virtual clock advance independently.

| Code under test                     | Test clock                            | How to control time                                                         |
| ----------------------------------- | ------------------------------------- | --------------------------------------------------------------------------- |
| Nautilus timers in Rust             | `VirtualClock::new()`                 | `clock.advance_time(target_ns, true)` sets the time and returns due events. |
| Nautilus timestamps in Python       | `Clock.new_test()`                    | `clock.set_time(target_ns)` sets the timestamp without firing timers.       |
| Tokio timeouts, retries, and sleeps | `#[tokio::test(start_paused = true)]` | `tokio::time::advance(duration).await` advances the test runtime's clock.   |

In Rust, `VirtualClock::advance_time` returns due events without running their callbacks. To test callback
effects, pass the events to `clock.match_handlers(events)` and call `handler.callback.call(handler.event)`
for each handler.

For Tokio tests, enable the `test-util` feature. Pausing time affects only the test's current-thread
runtime. Tasks on the separate Nautilus live runtime (`get_runtime()`) still use real time.

- Let the task register its timer before calling `advance`. Tokio rounds fractional millisecond deadlines
  up to the next millisecond tick. Advance to that tick and wait for the task to process the expiry.
  When order matters, step through distinct ticks one at a time. A single jump can make several timers
  ready at once.
- Paused Tokio time can advance to the next timer when the runtime is idle. If time must stay fixed,
  poll the condition with `tokio::task::yield_now().await` and a bounded `std::time::Instant` deadline.
  The sleeps in `wait_until_async` can advance the clock past the boundary under test.
- If time is paused, call `tokio::time::resume()` before using `tokio::time::timeout` to bound real I/O
  or work on another runtime. Otherwise, the timeout can expire before that work has a chance to finish.

If you cannot control the clock, configure a short interval that preserves the behavior under test.
Avoid assertions on elapsed wall time.

## Waiting for asynchronous effects

Avoid bare sleeps such as `tokio::time::sleep(Duration::from_millis(500)).await` or `await asyncio.sleep(0.5)`.
They waste time when the work finishes early and fail intermittently when a busy runner takes longer.
Use a timeout that allows for a loaded CI runner and stop waiting as soon as the effect occurs.

### Wait for an event

Prefer a channel, event, future, or task handle the test owns. For example, if a mock server forwards
subscription requests to a channel or queue, wait for the request and check its contents.

```rust tab="Rust"
use std::time::Duration;

let request = tokio::time::timeout(Duration::from_secs(5), requests.recv())
    .await
    .expect("timed out waiting for a subscription request");
assert_eq!(request, Some(expected));
```

```python tab="Python"
import asyncio

async with asyncio.timeout(5):
    request = await requests.get()

assert request == expected
```

If a notification only signals that state may have changed, subscribe before reading the authoritative
state. Recheck it after every notification so you cannot miss a transition between reading and waiting.

### Poll when no suitable signal exists

In Rust, import `wait_until` (synchronous tests) or `wait_until_async` (async tests) from
`nautilus_common::testing`. The async function requires `nautilus-common/live`.
In Python, pass a synchronous predicate to `eventually`.
For example, while a node starts concurrently, wait for its handle to report that it is running.

```rust tab="Rust"
use std::time::Duration;

use nautilus_common::testing::wait_until_async;

wait_until_async(|| async { handle.is_running() }, Duration::from_secs(10)).await;
```

```python tab="Python"
from nautilus_trader.testkit.functions import eventually

await eventually(lambda: handle.is_running, timeout_secs=10.0)
```

### Check that an event did not occur

A request handler can return while a background task is still sending messages. Before asserting that
no event arrived, wait for a signal that rules out any further delivery from that request.
Use a later message on the same channel as that signal only if the protocol guarantees that every
event from the request arrives before that message. Check all preceding messages for the unwanted event.

If the guarantee is that no event occurs during a specific interval, observe the entire interval.
Use a [controllable clock](#control-time-in-tests) and preserve the order of intermediate timers.
Jumping straight to a cancellation deadline can hide an earlier retry. Use a fixed sleep only when
the elapsed window itself is under test.

## Mocks

Prefer hand-written stubs that return fixed values over mocking frameworks. Use `MagicMock` only to
assert call counts or arguments, or to simulate complex state changes. Avoid mocking the objects
you test.

## Code coverage

Aim for high coverage without sacrificing error handling or changing the architecture solely for
tests. Some branches remain untestable without modifying production behavior. For example, the final
condition in a defensive if-else block may trigger only for unexpected values. Leave these checks
in place so future changes can exercise them if needed.

Design-time exceptions can also be impractical to test, so 100% coverage is not the target.

## Excluded code coverage

We use `pragma: no cover` comments to [exclude code from coverage](https://coverage.readthedocs.io/en/coverage-4.3.3/excluding.html) when tests would be redundant.
Typical examples include:

- Asserting an abstract method raises `NotImplementedError` when called.
- Asserting the final condition check of an if-else block when impossible to test (as above).

Such tests are expensive to maintain because they must track refactors while providing little value.
Keep concrete implementations of abstract methods fully covered.
Remove `pragma: no cover` when it no longer applies and restrict its use to the cases above.

## Debugging Rust tests

Use the default test configuration to debug Rust tests.

To run the full suite with debug symbols for later, run `make cargo-test-debug` instead of `make cargo-test`.

In IntelliJ IDEA, adjust the run configuration for parametrised `#[rstest]` cases so it reads `test --package nautilus-model --lib data::bar::tests::test_get_time_bar_start::case_1`
(remove `-- --exact` and append `::case_n` where `n` starts at 1). This workaround matches the behavior explained in [rust-analyzer issue 8964](https://github.com/rust-lang/rust-analyzer/issues/8964#issuecomment-871592851).

In VS Code you can pick the specific test case to debug directly.

## Debugging Python and Rust

Build the PyO3 extension with the workspace's `debug-pyo3` Cargo profile when a native debugger
needs Rust symbols:

```bash
make sync
(
  cd python
  CARGO_TARGET_DIR=../target \
    uv run --no-sync maturin develop --profile debug-pyo3
)
```

1. Start the Python program or notebook with the Python debugger.
1. Attach LLDB or GDB to that Python process for Rust breakpoints.

The repository does not generate editor launch configurations, so configure both debugger sessions in the
editor you use.

## Data type testing

Each data type flows through multiple layers of the platform. The table below shows where
existing types are tested, so new types can follow the same pattern.

### Test layer matrix

| Layer                  | Location                                    | What it covers                                             |
| ---------------------- | ------------------------------------------- | ---------------------------------------------------------- |
| DataEngine subscribe   | `crates/data/tests/integration/engine/`     | Engine processes subscribe/unsubscribe commands correctly. |
| DataEngine publish     | `crates/data/tests/integration/engine/`     | Engine routes published data to the message bus.           |
| DataActor subscribe    | `crates/common/src/actor/tests.rs`          | Actor subscribes and receives data via typed publish.      |
| DataActor unsubscribe  | `crates/common/src/actor/tests.rs`          | Actor stops receiving data after unsubscribe.              |
| PyO3 actor dispatch    | `crates/common/src/python/actor.rs`         | Rust handler dispatches to Python `on_*` method.           |
| Python Actor subscribe | `python/tests/unit/common/test_actor.py`    | Subscribe signatures and registration requirements.        |
| Python Actor unsub     | `python/tests/unit/common/test_actor.py`    | Unsubscribe signatures and registration requirements.      |
| Adapter live tests     | `docs/developer_guide/spec_data_testing.md` | Live tests with DataTester or a custom actor.              |

### Coverage per data type

The following table shows which layers have test coverage for each data type.
Use this as a checklist when adding a new type.

| Data type           | Engine | Actor (Rust) | PyO3 dispatch | Actor (Python) | Adapter spec |
| ------------------- | ------ | ------------ | ------------- | -------------- | ------------ |
| `InstrumentAny`     | ✓      | ✓            | ✓             | ✓              | ✓            |
| `OrderBookDeltas`   | ✓      | ✓            | ✓             | ✓              | ✓            |
| `OrderBookDepth`    | ✓      | ✓            | ✓             | ✓              | ✓            |
| `OrderBook`         | ✓      | ✓            | ✓             | ✓              | ✓            |
| `QuoteTick`         | ✓      | ✓            | ✓             | ✓              | ✓            |
| `TradeTick`         | ✓      | ✓            | ✓             | ✓              | ✓            |
| `Bar`               | ✓      | ✓            | ✓             | ✓              | ✓            |
| `MarkPriceUpdate`   | ✓      | ✓            | ✓             | ✓              | ✓            |
| `IndexPriceUpdate`  | ✓      | ✓            | ✓             | ✓              | ✓            |
| `FundingRateUpdate` | ✓      | ✓            | ✓             | ✓              | ✓            |
| `InstrumentStatus`  | ✓      | ✓            | ✓             | ✓              | ✓            |
| `InstrumentClose`   | ✓      | ✓            | ✓             | ✓              | ✓            |
| `OptionGreeks`      | ✓      | ✓            | ✓             | ✓              | ✓            |
| `OptionChainSlice`  | ✓      | ✓            | ✓             | ✓              | ✓            |
| `CustomData`        | ✓      | ✓            | ✓             | ✓              | -            |

The DataEngine handles `SubscribeOptionChain` and `UnsubscribeOptionChain`. Its `OptionChainManager`
assembles `OptionChainSlice` from per-instrument greeks and quotes. See the engine tests in
`crates/data/tests/integration/engine/option_chain.rs`.

### Adding a new data type

When introducing a new data type, add tests at each layer:

1. **DataEngine** (`crates/data/tests/integration/engine/`): Add `test_execute_subscribe_<type>` and
   `test_execute_unsubscribe_<type>` tests. Follow the pattern in existing subscribe tests:
   register client, build command, call `engine.execute`, assert subscription list.

1. **DataActor Rust** (`crates/common/src/actor/tests.rs`):
   - Add `received_<type>: Vec<Type>` field to `TestDataActor`.
   - Implement the `on_<type>` handler in the `DataActor` trait impl.
   - Add `test_subscribe_and_receive_<type>` and `test_unsubscribe_<type>` tests.
   - Use the typed publish function (`msgbus::publish_<type>`), not `publish_any`,
     for types that use `TypedHandler` routing.

1. **PyO3 actor dispatch** (`crates/common/src/python/`):
   - Register the payload, callback name, and Python conversion in `data_events!` in `delivery.rs`.
   - In `actor.rs`, implement `on_<type>` on `PyDataActorInner` with `call_data_hook` and expose
     the callback on `PyDataActor` with `#[pyo3(name = "on_<type>")]`.
   - Add `"on_<type>"` to `TrackingActor.TRACKED_METHODS` in the inline Python test class.
   - Extend `test_python_dispatch_typed_callback_matrix` for direct `on_<type>` calls and
     `test_default_callback_during_exclusive_borrow` for the default callback.
   - Extend `test_detached_data_event_runs_its_hook_without_actor_access` for both delivery modes.
     Synchronous delivery calls `handle_<type>`. Queued Python delivery bypasses that handler
     and dispatches through `DataDelivery`.

1. **Python Actor** (`python/tests/unit/common/test_actor.py`):
   - Add the payload to the `sample_objects` fixture. Pair the callback name with its sample key
     in `TYPED_CALLBACKS` and add the signature to `DATA_CALLBACK_SIGNATURES`.
   - Add both subscription methods to `REGISTRATION_REQUIRED_SIGNATURES` and
     `_subscription_registration_cases()`. Check that each method rejects an unregistered actor.
   - In a registered actor test, verify that the callback receives the published value after
     subscription and stops receiving it after unsubscription.

1. **Documentation**: Add entries to `actors.md` callback table, `strategies.md` handler
   signatures, `adapters.md` subscribe method stubs, and `spec_data_testing.md` test cards.

:::tip
Search for an existing type like `instrument_close` or `funding_rate` across all five layers
to find concrete examples of the patterns described above.
:::
