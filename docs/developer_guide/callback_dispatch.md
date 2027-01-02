# Callback Dispatch Contract

This page is the implementation contract for the queued callbacks of user components: actors,
strategies, and execution algorithms. It defines the ownership, ordering, and progress requirements
that the runtimes and the dispatch machinery uphold.
The [design principles](design_principles.md#queued-callback-dispatch-requirements) explain the policy.

For the behavior that authors of these components rely on, see
[Callback Queueing](../concepts/callback_queueing.md).

:::info[Delivery by runtime]
A backtest queues canonical callbacks during `BacktestEngine.run()` and `end()`. Between streaming
batches, signals reach their subscribers before publication returns. Live nodes queue canonical
callbacks while their event loop runs.
:::

Read this page by purpose:

- **Overview**: [Delivery paths](#delivery-paths) shows which path an event takes and where each
  runtime drains its queue.
- **Normative contract**: [Ordering](#ordering-and-reentrancy), observable state, bounded progress,
  and [drain boundary design](#drain-boundary-design) define the requirements for queued delivery.
- **Implementation**: [Implementation limits](#implementation-limits) and
  [runtime integration](#runtime-integration) state what each runtime delivers and where each
  guarantee ends.
  [Runtime Conformance Contract](runtime_conformance.md) maps source and representative checks.
- **Private implementation details**: [Dispatch primitives](#private-dispatch-primitives), command
  transports, and storage accounting describe how the machinery enforces those requirements.

For failure messages and corrective action, see [reentrancy and dispatch diagnostics](#reentrancy-and-dispatch-diagnostics).

## Delivery paths

Component code runs from event dispatch or from a synchronous entry. The delivery selection of the
runtime thread decides when a canonical handler runs.

```mermaid
flowchart TD
    Event[Publication, historical response, or timer firing]
    Event --> Scope[Publication scope reserves an ordinal]
    Scope -->|Raw Python topic callable| Raw[Runs before the publication returns]
    Scope -->|Callback passed to the clock with a timer| Direct[Called directly by time-event handling]
    Scope -->|Canonical handler| Select{Delivery selection of the thread}
    Select -->|Synchronous| Sync[Handler runs before the publication returns]
    Select -->|Queued| Admit[Admission reserves a slot, then copies the event]
    Admit --> Queue[Callback queue, ordered by publication ordinal, then admission ordinal]
    Queue --> Drain[Drain at a safe boundary]
    Drain -->|Native component| Native[Access held for the whole handler]
    Drain -->|Python component| Python[Prepare under access, release it, then run Python]
    Call[Lifecycle or persistence call, command endpoint, or market exit]
    Call --> Entry[Synchronous entry runs in steps and returns after its effect applies]
```

Only canonical handlers queue, and only while the thread selects queued delivery. Raw Python
callables and synchronous entries never queue.

- **Checked access**: Under queued delivery and during synchronous component-state publication,
  synchronous entries and the Python facade methods that reach component state take checked access
  to the component. A call that finds its component busy does not run.
  [Synchronous entries](#synchronous-entries) gives the outcome for each entry.
- **Queue-capable routes**: Dispatch calls the installed handler directly. Only the handlers listed
  under [private dispatch primitives](#private-dispatch-primitives) queue. A callback passed to the
  clock with a timer is not among them.

Each path has its own section: [raw Python subscribers](#raw-python-subscribers),
[shared actor delivery](#shared-enforcement-points), [detached delivery](#detached-delivery) for
Python components, and [synchronous entries](#synchronous-entries).

Synchronous delivery is the default selection of a thread. The runtimes select queued delivery and
drain as follows:

- **Backtest**: `BacktestEngine` selects queued delivery for `run` and `end`. It drains callbacks
  after startup data commands, each replay row, each venue settlement pass, each buffered
  execution-client order event, and each timer handler. [Backtests](#backtests) states what settles
  before simulated time advances.
- **Live run**: `LiveNode` selects queued delivery for Rust `run` and `run_with_mode` and Python `run`
  and `run_async`. Startup reconciliation settles pending callbacks before each mass status and runs
  one bounded pass after each reconciliation step. See [startup reconciliation](#startup-reconciliation).
  The loop runs one bounded pass per iteration and after each reconciliation event,
  and yields while callbacks are pending. After client disconnection, a final pass settles callbacks
  before the first buffered message and after each message. See
  [live running loops](#live-running-loops).
- **Standalone live lifecycle**: `LiveNode::start` and `stop` run no event loop and deliver
  synchronously. `start` rejects a thread that has queued delivery selected. Keep synchronous
  delivery selected until `stop` returns.
- **Other callers**: Between streaming backtest batches and outside a run, the selection of the
  calling thread applies.
- **Fatal failure**: The dispatcher keeps the first fatal failure and delivers no further callbacks.
  After a latched failure, backtest abort cleanup and live shutdown stop the active strategies. A
  failure latched by the end of startup reconciliation stops live startup before the trader
  starts. When a running-loop drain reports the failure, a live node shuts down and skips residual
  events and the final pass. A failure during the final pass ends that pass. See
  [failure cleanup](#failure-cleanup).

## Worked callback sequence

During a backtest, assume event A
has two eligible recipients, strategies S1 and S2, and event B has recipient S3. There is no unrelated pending
work, and all required access is available at each drain boundary.

```text
Publication A
  |  Reserve publication ordinal before synchronous subscribers run
  |  Admit S1(A), creating root R; admit S2(A) under the same root
  v
Callback queue: [ S1(A) | S2(A) ]                         root R
  |
  |  Enclosing runtime borrows end
  v
Safe boundary: drain callbacks
  |
  +-- S1(A) runs                                          root R
  |     |
  |     +-- publish B --> queue S3(B) after S2(A)         root R
  |     |                (no recursive S3 invocation)
  |     |
  |     +-- send C -----> command transport retains C     root R
  |                      (owner thread; context preserved)
  |
  +-- S2(A) runs                                          root R
  |
  +-- S3(B) runs                                          root R

Callback order: S1(A) --> S2(A) --> S3(B), even across bounded drain passes
Budget:         three completed deliveries charged to R,
                even across bounded drain passes

When the runtime processes C (timing depends on the runtime):
  restore R --> handle C --> any resulting callbacks retain R
                            and queue by publication/admission order
  C itself consumes no callback delivery budget
```

Nested publication B waits behind A's pending recipient. Callbacks and the command retain root R.

The callback order above does not specify when C executes relative to S2(A) and S3(B).
[Backtest settlement and live scheduling](#runtime-integration) determine command processing between
callback passes. R stays alive while C or other retained descendants own it. Yielding does not reset its
budget. Sending from a foreign thread or an unrelated task does not inherit R automatically.

## Terminology

| Term          | Meaning                                                                                              |
| ------------- | ---------------------------------------------------------------------------------------------------- |
| Publication   | One event publication whose ordinal is reserved before synchronous subscriber work.                  |
| Admission     | Reservation of callback count, known storage, and queue position before capture construction.        |
| Slot          | One ordered queue entry, whether reserved, ready, or cancelled.                                      |
| Capture       | Owned values retained for a callback or invocation.                                                  |
| Root          | Causal ownership and cumulative delivery accounting shared by descendant work. No rollback.          |
| Retained work | Queued or suspended work that keeps its root alive beyond the current call or drain.                 |
| Drain         | One bounded pass over callback slots in order.                                                       |
| Safe boundary | Runtime-owned point for callbacks, after the enclosing operation completes and releases its borrows. |

## Implementation limits

| Area                                                  | Mechanism                                                                         | Limit                                                                   |
| ----------------------------------------------------- | --------------------------------------------------------------------------------- | ----------------------------------------------------------------------- |
| Actor delivery                                        | Ordered-delivery primitives. [Queue-capable routes](#private-dispatch-primitives) | Queued during backtest runs, backtest finalization, and live node runs  |
| [Root propagation](#callback-roots-and-budgets)       | Causal roots through retained work and command/event channels                     | Owner-thread ancestry. Independent scheduled firings                    |
| [Drain safety](#draining-and-progress)                | Backtest, live startup reconciliation, and live running-loop boundaries           | Standalone live startup and stop use synchronous delivery               |
| [Progress budgets](#callback-roots-and-budgets)       | Completed callback deliveries charged per root                                    | No bound on callback duration or command-only loops                     |
| [Memory accounting](#storage-limits)                  | Retained-unit and known-storage limits                                            | Not a total-process memory cap. No user configuration                   |
| [Failure handling](#failure-cleanup)                  | Unwind restoration and guarded teardown                                           | Fatal errors stop all roots. No rollback of completed effects           |
| [Access and backends](#backend-compatibility)         | Private checked-access guards                                                     | Unchecked access and native/Python/dynamic parity outside the guarantee |
| [Observable state](#maintenance-and-observable-state) | Synchronous cache and facade effects                                              | Current cache state, not an event-time snapshot                         |

## Ordering and reentrancy

:::tip[What is reentrancy?]
Reentrancy occurs when code is entered again before an earlier call to that code returns. For example, a
message-bus subscriber publishes another message, causing nested delivery before the original publication
finishes. This can happen on one thread. It does not require parallel execution.
:::

Within one runtime thread, canonical actor, strategy, and execution algorithm callbacks must preserve
**publication order** across components and topics. The rule applies equally to idle and active
components. A nested publication must not overtake an earlier publication's pending deliveries,
including all recipients of the earlier publication. Independent nodes have no shared global ordering
guarantee.

Publication order does not fix the order among the recipients of one publication. That order follows
message bus subscriber order: priority, then pattern, then handler ID. Most data subscriptions of
actors and strategies use the default priority and a generated handler ID, which differs between
runs. The order among their callbacks for one publication is therefore unspecified and can differ
between runs, which can change what those recipients publish next. The determinism requirements in
this contract apply to the order of publications: for a given sequence of publications, queued
callbacks preserve that sequence.

Callbacks require **exclusive access** to their component and a delivery boundary at which enclosing
mutable runtime borrows have ended. Native and Python components must follow the same ordering
contract.

### Rationale

The ordering and access rules exist for three reasons:

- **Cause before effect**: If a callback for event A publishes event B, the pending eligible canonical
  callbacks for A run before the canonical callbacks for B. Synchronous fan-out delivers the nested
  publication first, so a later subscriber to both receives B before A.
- **No recursive delivery**: The dispatcher finishes the current queued delivery before it starts another.
  A hook can publish or send a command without draining the callback queue recursively, so the resulting
  canonical callbacks run after the hook returns. A Python hook that calls a synchronous lifecycle method,
  such as `stop()`, still runs the lifecycle hook before it returns.
- **No idle exception**: An idle recipient also waits for the
  [drain boundary](#completed-operation-boundaries). A hook delivered inside an operation can read partial
  state or reenter a resource that the operation still borrows. An exception for idle recipients would
  also make the callback order depend on which component was active at publication.

### Raw Python subscribers

Raw Python [topic messaging](../concepts/message_bus.md) delivers the original object synchronously to
subscribed callables, including during nested publication. It shares the runtime bus and topic space with
canonical custom-data subscriptions. The queued ordering requirement applies to canonical callbacks. Raw
callables stay synchronous. A nested publication from a raw callable must still preserve the publication order
of pending canonical deliveries.

## Maintenance and observable state

Component maintenance runs with each queued event, **before that event's author callbacks**. This includes:

- Indicator updates.
- Timer cleanup.
- Contingent-order handling.

Maintenance retains its applicable lifecycle rules when author callbacks are suppressed. Events
emitted by maintenance enter the same ordered dispatch mechanism.

### Cache state and eligibility

Each callback receives the event that triggered it and reads the [cache](../concepts/architecture.md#cache)
as it stands when the callback runs. The immutable event payload records the event; the cache records
**current state**. Ordered delivery does not provide an event-time cache snapshot.

- **Completed operations**: The runtime invokes queued callbacks only at [completed-operation
  boundaries](#completed-operation-boundaries), after the enclosing synchronous operation has completed and
  released its mutable borrows.
- **Later state**: The cache can already include later events from the same operation, work from other
  venues, and the synchronous effects of earlier callbacks.
- **Synchronous effects**: Engine cache mutations and direct facade effects stay synchronous.
- **Indicators**: Indicator updates run with event delivery, which preserves their order relative to the
  corresponding callbacks.

For example, a venue can accept and fill a marketable limit order in one matching operation, so its
`OrderAccepted` callback can find the order `Filled`. The order emulator publishes the transformed
order's `OrderInitialized`, applies `OrderReleased`, and then publishes the release. Both callbacks can
find the order `Released` if it has not advanced again before they run.

[Callback Queueing](../concepts/callback_queueing.md#state-a-handler-reads) states these rules for
authors. Framework maintenance that runs with the event follows the same rules:

- **What happened**: Use the event payload, and the order's event history when needed, to determine
  what happened at that event. Do not infer it from the cached state: a fill callback can find the
  order closed by a later cancel.
- **What to do now**: Check the current status or predicate that the action requires.
- **Tracked state**: Code that refreshes tracked state from the cache must count a later, undelivered
  event once. Either leave that event out for its own callback to apply, or apply it now so that its
  own callback finds no difference left.

Author callbacks require eligibility at **both event arrival and delivery**. Stop, reset, or retirement
must not carry old callbacks into a new registration or [lifecycle](../concepts/actors.md#lifecycle) generation.

#### Why delivery provides no event-time snapshot

A callback waits until the operation that produced its event has completed. One operation can apply several
events: two fills in one simulated matching pass, a fill and its position event, or a received batch of cancel
confirmations. The cache holds all of them before the first callback runs. To read an intermediate state from
the cache itself, a callback would have to run between those steps, inside the operation. That is the
reentrancy that ordered delivery removes.

The alternative is to preserve or reconstruct a separate view of the cache for each event. The design rejects
it for three reasons:

- **Scope**: A callback can read any cache entry, so a copy of the state that one event changed is not
  sufficient. A view must cover the whole cache for as long as a callback for it is pending.
- **Cost**: Preserving that history costs storage and work, in backtest and live.
- **Stale decisions**: A callback that reads an earlier state can decide on a premise that no longer holds.
  For example, it finds an order open and tries to cancel it after the order has filled.

The event payload carries the facts of its own event: a fill carries its `last_qty` and `last_px`, and
`PositionOpened` and `PositionChanged` carry the position quantity after their fill. When a callback runs, the
operation that produced its event has finished applying its cache updates. Live trading has the same relation
to the venue, whose state can advance beyond the latest report that the node has received.

Synchronous delivery does not provide an exact view for each event either. In a fan-out, a later subscriber
can see synchronous changes that an earlier subscriber made.

## Bounded progress

A **drain** processes queued callbacks in order, attempting delivery when permitted. Pending callbacks
participate in the runtime's drain condition. Live execution uses bounded drain batches and yields
between them. [Startup reconciliation](#startup-reconciliation) and a
[reconciliation batch and the final shutdown drain](#live-running-loops) run their
callback batches without yielding. Backtests finish pending work before advancing simulated time.
Runaway callback chains produce an explicit fault.

Queue overflow records a fatal error and halts execution at a safe boundary. It must neither
silently discard callbacks nor interrupt an operation midway through its synchronous effects.
Already completed effects are not rolled back by callback dispatch.

## Drain boundary design

Runtime integration must concentrate callback draining at a small set of explicit ownership boundaries. **The
runtime owns drain scheduling**. Individual dispatch and flush methods must not each acquire their own
draining policy. This keeps borrow release, callback ordering, and failure handling in a small number of
places and limits repeated drain calls, async propagation, and error plumbing.

Each boundary must identify:

- Which component, engine, and cache borrows have ended.
- Which callbacks may run next.
- Which lifecycle path handles failure.

Keep shutdown and ownership cleanup under that lifecycle owner. Callback dispatch must not introduce
a parallel lifecycle or recovery state machine. On failure, stop further dispatch, preserve the error,
and release retained ownership in the order required by the cleanup contract. After a fatal failure is
latched, let the current operation finish its synchronous effects. Before dispatching the next independent
command, event, or replay row, including the next item of a collected batch, check the latch and stop if
it is set. Checking only at the next drain is too late. The live node is an intentional exception inside one
loop iteration: see [live running loops](#live-running-loops).

Use the smallest set of boundaries that satisfies ordering, progress, and ownership requirements. Moving a
drain outward is valid only when it preserves those requirements. Verify boundary placement with exact
callback sequence tests, including continuation across bounded drain passes. Fewer drain sites alone do not
establish correctness. In the synchronous core and backtesting, deterministic callback order stays a
requirement.

### Completed-operation boundaries

A drain boundary follows a completed runtime operation: the enclosing synchronous operation has applied
its effects and released its mutable engine, venue, and client borrows. Other pending work, such as a
report future, can still hold borrows compatible with the callback's access.

The runtime runs these turns in addition to the startup, settlement, live running-loop, and stop drains
that [runtime integration](#runtime-integration) describes. Each turn delivers in bounded passes:

- **Backtest turn**: Repeats passes until no callback remains. Commands stay queued throughout the turn.
- **Live turn**: Runs one pass. While the loop runs, a later turn or the next loop drain delivers the
  remaining callbacks. The settlement before a startup mass status repeats passes until no callback
  remains.

**Backtest**:

- After each replay row, once venue routing and data-engine processing return.
- After each pass over all active venues in `settle_venues`, once for command processing and once for
  matching-engine iteration, after the exchange borrows are released.
- After each buffered execution-client order event.

**Live**:

- After each event in `LiveNode::process_reconciliation_events`, once submission confirmation and any
  applicable fill-deduplication bookkeeping finish.
- Before `LiveNode` reconciles each startup mass status, and after each step of that reconciliation.
  [Startup reconciliation](#startup-reconciliation) lists the steps.

Do not deliver callbacks at these points:

- **Inside a venue or matching operation**: A callback sees partial state. For example, a fill callback
  reads the quote before the one that caused the fill, and a send to the venue's quote endpoint borrows
  the exchange again and panics.
- **Inside an execution report**: The execution engine holds its mutable borrow while it applies the
  report's events.
- **Within an execution batch envelope**: Finish the batch's pre-dispatch observation, member dispatch,
  and applicable post-dispatch bookkeeping before delivering callbacks.
- **Between commands in a collected batch**: A turn there makes callback effects visible to later
  siblings and can change the order of subsequently enqueued work. Commands sent through the synchronous
  sender still stay queued for a later drain. Add a turn there only for a named ordering requirement.

A single drain at the end of backtest settlement is too coarse: callbacks then run after work that
follows their operation. This changes order histories and lets callbacks find state from later
operations.

### Scheduling and ownership boundaries

Keep `actor::drain_callbacks(budget)` as the common operation: it processes a bounded batch and
returns whether callbacks remain or dispatch failed. Backtest settlement and live scheduling own
the repetition around that operation. Prefer these small runtime-specific loops over a shared
scheduler with runtime modes, lifecycle state, or policy objects. Share more code only when doing
so removes duplication without adding those mechanisms.

The boundary map gives, for each boundary, how the runtime integrates it, which ownership it retains
and releases, and the sequences that its tests must assert.

| Runtime and boundary            | Integration                                                                             | Retained ownership and release                                                       | Required test evidence                                                                                      |
| ------------------------------- | --------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------- |
| Backtest startup                | Settles data commands and callbacks. Leaves trading commands queued                     | Startup engine borrows end before settlement                                         | Startup callback sequence before the first input. Trading commands remain queued                            |
| Backtest event settlement       | `drain_command_queues` after engine work and each timer handler                         | Enclosing engine and venue borrows end before settlement                             | Callback-generated commands settle before the next timer or time advance                                    |
| Backtest normal stop            | Settles due work, stops trader, settles stop-generated commands, then stops engines     | Trader and engine borrows end before callback delivery                               | Exact stop-generated command and callback sequence                                                          |
| Backtest failure and teardown   | Abort cleanup and guarded callback clearing                                             | Owned synchronous work releases before captures are cleared                          | Fatal-abort discard and rejection while external roots remain                                               |
| Live startup                    | Settles before each mass status, after each step, after trader start, then running-loop | Connection and mass-status futures retain borrows until completion or cancellation   | Instruments precede execution connection. Native and Python callbacks run after enclosing borrows end       |
| Live event settlement           | Bounded running-loop passes with yield and stop checks                                  | Synchronous event-handler borrows end before the next drain                          | Exact callback sequence, batch continuation, stop eligibility, and no added yield for channel-only work     |
| Live report requests            | Serializes report families. Commands use shared client access. Instrument updates defer | Shared client borrows span loop iterations and end before deferred instruments flush | Hold a report pending while exercising the real callback route. Prove access safety and subsequent progress |
| Live normal stop                | Residual deadline and final buffered dispatch. Standalone runner retains channels       | Report futures drop before deferred-instrument flush and client disconnection        | Pending-report completion, timeout, and shutdown cancellation preserve ordering                             |
| Live fatal failure and disposal | Node shutdown handles failure. Disposal clears without delivery                         | Kernel disposal precedes retained-runner release and guarded clearing                | Stop-generated work is discarded. External roots still reject clearing                                      |
| Live hosted-run abandonment     | Dropping the run future can leave shutdown incomplete                                   | Report futures drop before the node returns. Later disposal attempts cleanup         | Distinguish awaited cancellation from abandonment. Verify capture release and guarded cleanup               |

Live ownership is implemented by the [execution-client facade](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/src/execution/client.rs),
[report-task lifecycle](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/src/node/reconciliation.rs),
[node lifecycle](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/src/node/mod.rs), and
[Python hosted-run owner](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/src/python/node.rs).

### Backtest boundaries

Backtest settlement is the reference for concentrated scheduling, not a single end-of-timestamp drain. Timer
handlers settle their work before the next handler, including at the same timestamp. Venue processing releases
its borrow before settlement. Moving all drains to the outermost loop would change these boundaries. Startup's
data-command and callback pass also cannot use unrestricted settlement without changing when trading commands
execute.

A successful `run(streaming=True)` delivers the batch's admitted callbacks before returning. A signal
published between batches reaches its subscribers before `publish_signal` returns, even if the caller
never resumes the engine. Venue commands deferred to a later batch retain their settlement schedule.

The engine selects queued delivery on the calling thread for the duration of `run` and `end`. It restores
the caller's selection on return. On a recoverable replay error, the engine delivers callbacks already
admitted before returning the error.

When a native panic unwinds out of either call, the engine marks the run as failed and discards pending
callbacks, commands, and buffered execution events before propagating the panic. Subsequent `run` and `end` calls
report `RuntimeUnwound`. Dispose of the engine or reset it successfully before starting a new run.
Reset cancels the failed run's outstanding timers, including strategy-managed order expiries, before
invoking component reset hooks.
A panic in a stop hook can leave the trader in `Stopping`, which requires disposal. Externally retained
callback roots can delay cleanup until their owners release them. Release builds use `panic = "abort"`
and terminate the process on a native panic.

### Live startup and standalone lifecycle

#### Startup ordering

Preserve startup ordering: instrument events reach the cache before execution clients connect and
before subscription commands are handled.

After successful live startup, `run_with_mode` drains queued startup callbacks right after trader
and controller start so observer failures or trader state transitions abort startup before entering
`RUNNING`, and then runs the first running-loop drain after plug-in start and startup system
dispatch, before selecting another channel message. Avoid adding other early drains unless an
identified producer and ordering requirement establish a need for one.
[Startup reconciliation](#startup-reconciliation) also drains early: one mass status can publish
more events than the [storage limits](#storage-limits) admit.

Connection futures hold mutable engine borrows across their awaits. The mass-status request during
startup reconciliation holds a shared execution-client borrow across its await. Their completion alone
does not justify another drain site. Replay and startup failures take separate exits and require their
own ownership proof.

No callback turn runs during client connection. Callbacks admitted there stay queued and count toward
the [storage limits](#storage-limits). Startup reconciliation settles them before it reconciles a mass
status. If reconciliation is disabled or no client returns a mass status, they stay queued until the
post-trader-start drain. [Live running loops](#live-running-loops) states where each other startup
exit settles them.

#### Startup reconciliation

`LiveNode` reconciles the mass status of each execution client in one synchronous call. The
mass-status request has completed and released its client borrow. The node runs callback turns at
these boundaries, where it holds no cache, engine, or client borrow:

- **Before each mass status**: The node repeats passes until no callback remains. A callback admitted
  before reconciliation therefore runs before the first correction, not between the steps of one.
- **After each step**: `ExecutionManager::reconcile_execution_mass_status` runs one bounded pass after:
  - Each order report it collects. An external order publishes `OrderInitialized` in this step.
  - Each group of fills that has no order report.
  - Each order event it applies, once the fill-deduplication bookkeeping of that event finishes.
  - Each event of a position correction.

The node does not yield or poll stop signals between these passes. Raw report publication runs no
pass: no canonical handler can subscribe to the raw report topics.

Pending callbacks stay bounded for any number of reports. Before the trader starts, the strategy that
owns an order is the only canonical subscriber to its order and position events. A step therefore
admits at most a few callbacks, an order event and the position events of a fill, and one pass
delivers more than that. If a step admits more than one pass delivers, the remainder runs after
later steps. The bound does not cover a raw subscriber that publishes to a canonical route for each
report: those callbacks stay queued until the first pass after raw report publication.

The trader starts after reconciliation, so these callbacks reach components that have not started:

- **Order and position events**: The provided handlers run only their maintenance. A strategy cancels
  the GTD expiry timer of an order that a terminal event closes, and an execution algorithm updates
  the spawn accounting of its orders. No author hook runs. A callback still pending when the trader
  starts also skips its hooks, because its component changed lifecycle state after admission.
- **Historical responses**: A response follows the state of its request. The hooks of a request issued
  before the run can run in the settlement before a mass status. Under synchronous delivery they run
  when the node handles the buffered response, which also precedes reconciliation.
- **Python actor timer**: `on_time_event` runs in every component state. A timer that fires during
  connection calls the hook in the settlement before the first mass status. If the node reconciles
  no mass status, the callback stays queued until the trader starts, and the lifecycle change then
  suppresses the hook.
- **Overridden `handle_*` methods**: The override decides its own eligibility. An override on an order
  or position route runs between the steps of a correction, when the cache holds orders whose
  collected events are not yet applied.

On callback failure, the node stops startup before the trader starts:

- **Latched during a mass status**: Reconciliation finishes that mass status, because a partial
  correction cannot be replayed. Its remaining passes deliver nothing.
- **Before each mass status request**: The node checks the fatal latch and requests no further
  mass status.
- **Before the next mass status**: The settlement returns the failure, including a non-latching
  `Active` error, and the node does not reconcile that mass status.
- **End of startup reconciliation**: The node checks the fatal latch before the trader starts. The
  check also runs when reconciliation is disabled or no client returns a mass status, so a failure
  latched during connection stops startup.
- **After the check**: `start_trader_and_controllers` drains queued callbacks after trader and
  controller start and verifies that the trader remains `RUNNING`. A failure latched by a start hook
  or startup observer, or a callback that moves the trader out of `RUNNING`, aborts live startup and
  stops active children before the node enters `RUNNING`.

`run` and `run_with_mode` return the failure after the node aborts startup and disconnects the
clients. Standalone `start` makes the same check. Its synchronous delivery queues no callback, so the
settlement and the passes do nothing.

The [live-node tests](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/tests/integration/node.rs) assert these sequences, and that a
mass status of 65,537 external orders starts the trader with no latched failure.

#### Standalone lifecycle restrictions

Standalone calls to `LiveNode::start` and `stop` do not run a continuous event loop. `start` returns with the
runner retained. Stop or abort processes the runner's pending messages. This path is a building block
for tests and embedding, and its callbacks are synchronous. A lone drain in
`finish_startup_trader` cannot provide queued callback continuation.

`LiveNode` selects queued delivery only in Rust `run`/`run_with_mode` and Python `run`/`run_async`,
which own the node's event loop. Standalone `start`/`stop` deliver synchronously. This
restriction concerns standalone startup, not a stop request through the handle of a node running its
event loop.

- **Startup rejection**: Standalone `start` returns an error when its thread has queued delivery selected.
  It makes this check before any startup step: it admits no callback, so it leaves none undelivered, and it
  does not change the node state. It does not silently fall back to synchronous delivery. An idle node
  stays idle and can still be started or disposed.
- **Delivery selection**: Keep synchronous delivery selected on the node's thread from the `start` call
  until standalone `stop` returns. `start` checks the selection once, at entry, and the standalone path has
  no event loop to deliver queued callbacks.
- **Python**: The Python `LiveNode` has no standalone start.

Standalone `AsyncRunner::run` uses the thread's delivery selection, which defaults to synchronous.
Its loop also drains pending callbacks when the caller selects queued delivery.

During a run, queued delivery applies to all canonical publications on the node's thread, including
publications from other host tasks while `run_async` is suspended.

The run restores the previous selection on return, unwind, or drop. After abandonment or a startup
abort with pending callbacks, dispose of the node before publishing again on the same thread.
Disposal releases pending captures without invoking their hooks.

#### Hosted-run cancellation and abandonment

Awaited cancellation of a hosted run drives graceful shutdown. Discarding that run while the host loop is
running can instead drop its future before shutdown completes. Callback delivery is not guaranteed on that
path. The [hosted Python test](#pending-report-tests) exercises this case with a report pending.

When the run future drops, it releases report borrows but does not itself run report-task cancellation
cleanup. It does not flush deferred instrument updates or remove targeted-query markers.

### Live stop and terminal cleanup

`LiveNode::finalize_stop` cannot alone own callback teardown: callers still hold channel receivers
and normal shutdown processes buffered events afterward. The `start`/`stop` path retains its runner,
whereas `run_with_mode` owns receivers locally. The terminal cleanup owner is `LiveNode::dispose`,
not normal stop or the end of the running loop.

:::info[Terminal ownership cleanup]
`LiveNode::dispose` performs callback cleanup in this order:

1. Dispose the kernel. Ensure no engine or component borrow remains before releasing the runner.
1. Release the retained runner and discard its pending messages, including work queued by stop
   callbacks during disposal.
1. Log any latched callback failure, then attempt to clear callback state. Log cleanup rejection
   without forcing a reset.

Disposal must not become another callback delivery loop. Preserve normal stop and runner reuse. Do not close
channels in normal stop or at the end of the running loop to make clearing succeed. Disposal owns release of
the retained runner.
:::

Dropping the runner does not prove that all roots are released. Clearing must still reject active scopes or
externally retained roots and report failure without forcing a reset. A rejected clear leaves callback state
intact. Disposal can be retried after the blocking ownership is released. Verify that:

- A rooted message in the retained runner blocks clearing before disposal and is released by disposal.
- Stop-generated rooted messages are discarded by disposal without callback delivery.
- A fatal running-loop latch clears on disposal when ownership permits.
- External ownership continues to block clearing.

### Required boundary verification

#### Sequence requirements

Boundary changes require exact sequence assertions for:

- Backtest startup data commands and callbacks before the first input, with trading commands queued.
- Live instrument processing before execution connection, plus any ordering that a queued route requires.
- Live startup reconciliation: a callback admitted before a mass status runs before its first
  correction, and the callbacks of each step run before the next step publishes.
- Same-timestamp timers and callback-generated commands before the next timer or time advance.
- Continuation across bounded passes, live stop eligibility, and no added yield for channel-only work.
- Normal stop-generated work versus fatal-abort discard, plus cleanup rejection while roots remain.
- Rejection of queued delivery with standalone live startup before callback admission, while
  preserving synchronous standalone behavior and handle-driven shutdown of a running node.

Exercise queued routes through real native and Python components. Private dispatcher tests alone
do not prove that runtime borrows end at the selected boundary.

The [native](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/backtest/tests/integration/backtest_engine) and
[Python](https://github.com/nautechsystems/nautilus_trader/blob/develop/python/tests/unit/backtest/test_backtest_engine_custom_data.py) backtests
check same-timestamp quotes followed by two timers. The first timer publishes enough signals to span
two drain passes. The second sees the managed book that the last signal requested, before time advances.
The live [pending-report test](#pending-report-tests) runs against a normal installed wheel.

When a market order opens a position, the queued Python fill hook can already read the open
position from the cache. If the hook publishes a signal, the strategy receives `PositionOpened`
before that signal. The native backtest covers a fill hook that submits a stop order. With synchronous
delivery, the stop's `OrderInitialized` hook runs inside the fill hook. With queued delivery, it runs
after the fill hook returns and the strategy receives `PositionOpened`.

#### Access enforcement

For each queued route, reserve through the shared admission mechanism and acquire checked component
access for invocation, at the [shared enforcement points](#shared-enforcement-points). Identify each
engine, client, and cache access the callback can reach: the actor allocation guard does not protect those
separate borrows or unchecked handles. The implementation must establish compatible access before invoking
the callback. A successful actor guard alone is insufficient.

For a Python component, prepare the invocation under checked access. End the inner borrow, drop the
allocation guard, and release any enclosing PyO3 receiver borrow before conversion, overridable attribute
lookup, hook invocation, or destruction that can run Python. Before each later author hook, check the fatal
latch, reacquire checked access, and revalidate registration identity, lifecycle generation, and delivery
eligibility. Release access again before invoking Python. The registry and facade share one allocation
address, and a facade method acquires the guard to reach the component state, so the guard excludes both.
Each registration has its own identity, including when the same allocation is registered again. Unchecked access remains outside the
guard. [Detached delivery](#detached-delivery) implements this sequence.

#### Pending-report tests

Use an explicit test synchronization point to hold a report request pending. Exercise the real callback route.
Assert its exact event and command sequence before and after you release the report. Cover successful
completion, timeout, shutdown cancellation, and hosted-run abandonment where the route is reachable.

Shared command access can proceed while the report is pending. Mutable client access must wait until
conflicting borrows end. Preserve publication order and report-future progress if the route needs deferral. Do
not turn a busy head at a declared safe drain boundary into an unbounded retry. The [fatal stalled-delivery
rule](#draining-and-progress) still applies.

The [live-node tests](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/tests/integration/node.rs) cover report serialization,
deferred instrument updates, and timeout and shutdown cleanup.

The [hosted Python test](https://github.com/nautechsystems/nautilus_trader/blob/develop/python/tests/integration/test_python_data_client.py) holds an order
report pending while a queued strategy receives a quote and publishes a signal. The reporting
execution client receives the signal hook's account query before report completion, timeout, or
shutdown cancellation. On completion, the test waits for the strategy to receive the reconciled
order acceptance before it requests shutdown. Canceling and awaiting the run task cancels the report
and leaves the node stopped.

The abandonment case drops the suspended coroutine after the account query, with its host loop still
running. The wrapper regains the node with a stop requested and its state still `RUNNING`. The Python
report hook observes cancellation before disposal.

A custom-data payload queued before the drop stays alive until disposal releases it without invoking
the strategy's data hook. Disposal can report a disconnect error because the Python client runtimes
have already closed. The [native disposal tests](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/src/node/mod.rs) cover retained runner
messages, fatal callback failures, and rejection of cleanup while an external root remains.

The [native hosted-run test](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/tests/integration/node.rs) holds an inline open-order report
pending and checks that the same execution client rejects a second report. It requests stop and drops
the run before shutdown advances. The pending collection ends without returning a response. Before node
disposal, the same client returns the expected report on a new request and accepts the mutable borrow
needed to disconnect.

## Runtime integration

The [root propagation tests](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/common/src/actor/dispatch.rs) cover retained continuations
and data and trading commands in synchronous and live runtimes, including deferred trading children.
Live data and execution event channels also preserve roots through mixed channel hops and
[startup buffering](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/live/src/node/mod.rs).

### Backtests

Backtests call the boundary drain after startup data-command batches, command and execution-event settlement,
and timer handlers. Each callback pass processes a bounded number of slots. Settlement continues while
callbacks or synchronous commands are pending before simulated time advances. Retained roots alone do not keep
settlement running. Startup leaves trading commands queued until normal settlement.

Each `drain_command_queues` iteration skips its final callback drain only when the queue is empty
and the drain would succeed without latching a failure. This boundary also delivers callbacks
queued by venue modules before command settlement.

In streaming backtests, worker-backed catalog replies for single-instrument quote and trade requests settle
under the originating data command's callback context. The backtest holds simulated time until the
catalog segment completes. Settlement has a 120-second wall-clock deadline per data command. A timeout
fails the run and requires an engine reset before replay can resume. The read-only worker releases its
resources when the in-flight catalog call returns.

Backtests also run the [completed-operation turns](#completed-operation-boundaries).

A latched failure stops settlement before the next queued command or buffered order event. Undispatched
commands stay queued for abort cleanup, and the unsent remainder of an execution client's batch is dropped.
The turn after a buffered order event returns its callback failure ahead of the balance check. When that
event also records a balance rejection, the returned error names only the callback failure, and the
portfolio keeps the rejection.

Dispatch errors propagate out of backtest execution and trigger abort cleanup. After a fatal dispatch
failure, cleanup cancels active market exits, including any still waiting for a timer after the trader
stopped, and logs an error for each one. It cancels strategy GTD expiry timers, stops active strategies
immediately, and calls `on_stop`. Cleanup skips `on_market_exit` and `post_market_exit`. Open simulated
positions remain in the cache for inspection.

Failed trader startup also stops the engines and discards pending synchronous commands. Abort
(`abort_run`), reset, and disposal release synchronous command batches before clearing callback
captures. Abort also discards the order events still buffered on execution clients, so a later
`end` does not send them. Externally retained work can still prevent
callback cleanup. A normal end (`end_impl`) drains residual work before clearing the dispatcher.

### Live running loops

Live running loops drain one bounded callback batch before selecting the next event and yield when callbacks
are pending. When a batch leaves callbacks pending, the loop can resume draining without another channel
message. Stop signals stay eligible between batches. If stop wins, the trader stops before the next pass.
Pending deliveries still perform required maintenance, and hooks that require a running component skip
the event. Between batches, `LiveNode` polls ready timers, reports, and channels in their usual priority order.

On callback failure:

- **Standalone runner**: Return the error without closing channels or discarding their messages.
- **Live node**: Trigger node shutdown and skip both the residual event window and final buffered
  dispatch. Discard pending channel messages, including commands queued by stop callbacks, when the
  receivers drop.

Both paths retain the fatal callback latch. They do not clear callback ownership.

After a latched failure, a live node applies the [backtest abort stop](#backtests) to its strategies.
A strategy whose stop waits for a market exit needs queued deliveries to complete that exit, so the
node does not wait for one:

- **Failure before shutdown**: The trader stop starts no market exit and stops each strategy at once.
- **Failure during a market exit**: The node forces pending strategies to stop before disconnecting
  clients.
- **Failure during disconnection or the final pass**: The trader has already finished its stop
  sequence. The node doesn't repeat it.

The stop does not complete an interrupted market exit or confirm its cancel and close requests, so
orders and positions can remain open at the venue.

If a loop drain exits on a non-latching `Active` error, the node still finishes trader shutdown
before disconnecting clients. It reports any managed stops still pending at that point.

Reconciliation event processing runs one bounded pass after each event, once the event's submission
confirmation and fill-deduplication bookkeeping finish. A reconciliation batch is one loop operation:

- The loop does not yield or poll stop signals between the batch's passes.
- Callbacks that exceed one pass's budget run after later events of the batch.

The live node does not stop work inside a loop iteration when a failure is latched. The next loop drain
reports the failure. This work still runs:

- **Reconciliation events**: The rest of the batch. A batch can hold one correction, such as the
  acceptance and fill of a synthetic order, and a partial correction cannot be replayed.
- **Other work in the iteration**: Inflight order queries, authoritative fill reports, report
  reconciliation, synthetic position reconciliation, and recovery-exhaustion and queue-state publications.

A reconciliation pass that returns an error, including a non-latching `Active`, does not end the batch.
[Startup reconciliation](#startup-reconciliation) applies the same rules within one mass status, then
stops startup on a latched failure.

During `run_with_mode`, the node can still reconcile carried reports and receive messages during
client disconnection after the last running-loop drain. Once shutdown releases the client and engine
borrows, the node settles all pending callbacks before reading the first buffered message and after
each message. Startup queue flushes skip callback settlement, including when connection or
reconciliation fails or a stop request arrives before trader startup. Standalone `stop()` flushes
also skip settlement.

The final pass visits the channels once. It handles timers, discards system events and commands,
then processes data events, data commands, execution events, and trading commands. A final historical
response reaches its callback before the node reads data commands. If the callback issues a request
and the disconnected client rejects it inline, the requester receives the terminal failure. Messages
sent to a channel the final pass has already visited drop with the receivers. A callback drain error
ends the final pass and propagates to the caller alongside any shutdown error.

During `run_with_mode`, a stop request can interrupt startup after the trader starts. The node
settles callbacks in bounded batches during the shutdown grace period, so a response hook can issue
a follow-up request while the client is still connected. The node then disconnects the clients and
runs the final pass. A callback failure ends the grace period early and skips the final pass.

If trader or plug-in controller startup fails during `run_with_mode`, the node runs the final pass
before returning the startup error. A buffered request can then receive its terminal rejection.

Disposal releases owned work before attempting callback cleanup, without delivering callbacks.

Live report futures can retain shared client borrows across loop iterations. A loop-top drain alone does not
establish safety for callbacks that require mutable client access. A route with such callbacks must
account for those retained borrows.

### Integration requirements

These requirements govern each runtime that selects queued delivery. A change that adds a canonical
route, moves a boundary, or selects queued delivery in another runtime must keep them:

- Deliver callbacks at the [completed-operation boundaries](#completed-operation-boundaries) and nowhere
  inside an operation.
- Queue canonical routes together whenever synchronous delivery on one could overtake a pending
  delivery on another. This includes ordered publications from a common producer, such as an order fill
  followed by its position events, as well as nested publications.
- Preserve the [independent ingress boundaries](#sender-types-and-ingress) when adding callback routes or
  introducing reusable invocation storage.
- Cover each live lifecycle phase outside terminal disposal with a drain boundary and an ownership owner.
- Establish native and Python ownership safety for every queued callback route.
- Validate queued callbacks through complete backtest and live runtime lifecycles.
- Prove deterministic callback sequences through native and Python components in the synchronous core and
  backtests. Include nested publication, fan-out, callback-generated commands, same-timestamp work, and
  continuation across drain batches. Final counts and balances alone do not prove ordering.

Public trading messages and their direct `dispatch()` path carry no callback context across threads. The
synchronous queue owns its contexts privately. Live command channels use the envelopes described below.
When a change adds a route or boundary, runtime drains alone prove neither live lifecycle integration
nor backend parity.

### Shared enforcement points

The following requirements apply to each canonical route wired for queued delivery. Each route supplies its
destination, event, handler, and eligibility rule, and its payload type supplies the known heap charge. A
route does not implement admission, access checks, or Python invocation.

This covers market data, signals and custom data, historical responses, order and position events, timers,
and execution algorithm event subscriptions. Include queue-state and socket-state subscriptions wherever
they can overtake a pending delivery.

- **Actor delivery**: Canonical subscriptions, default timers, and historical response handlers must call
  the same actor-delivery operation. The hosting runtime selects delivery on its thread, with synchronous
  delivery as the default. For queued delivery, reserve using the payload's known heap charge before
  copying the event. Acquire checked access before inspecting the destination type, and report busy,
  missing, and wrong type as distinct outcomes. Only canonical handlers take part, so
  [raw Python subscribers](#raw-python-subscribers) stay synchronous.
- **Lifecycle generation**: Native delivery binds the lifecycle generation at admission, as
  [detached delivery](#detached-delivery) does. The provided handlers use `is_running()` to skip author
  hooks after a lifecycle transition, even if the component has resumed under the same registration.
  Registration identity alone would let such a component receive an event admitted before the resume.
  An actor that overrides a `handle_*` method decides its own eligibility.
  - Quote, trade, and bar handlers still update indicators.
  - Strategy order handlers still cancel GTD timers for terminal events. GTD timer restoration and
    contingent-order handling require an eligible delivery.
  - Execution algorithm order handlers still perform spawn accounting for orders the algorithm owns.
  - Native strategy timer handlers skip managed GTD expiry and market-exit checks. The clock has consumed
    the alert, so a skipped GTD expiry is not retried, as for a firing while the strategy is stopped.
  - Delivery compares the lifecycle generation once, when the handler starts. A hook later in the same
    handler follows the synchronous sequence: a market-exit timer that completes a pending stop still
    calls `on_time_event`, and a specific order hook is followed by the aggregate hook.
- **Detached driver**: Each Python backend must send every queued author hook of its event routes
  through one driver on detached delivery, not through one callback type for each hook. Historical
  responses use one response driver that the backends share, because the driver also holds the callback
  of the request. At admission, bind the event to its registration and lifecycle generation. Prepare each
  step immediately before it runs, and recheck the route's delivery eligibility before each author hook.
  A driver must not run a complete handler first and then replay the hooks it recorded:
  - **Historical responses**: Run any typed payload hook first, then recheck the request before recording
    completion. Run `on_data_response` for each still-current envelope, recheck the request scope before
    the optional terminal callback, then drain ready groups. Ready groups wait while held warmup bars
    await a queued replay, and notify after it. A response of several instruments is one payload step:
    it calls `on_instrument` for each instrument without a recheck between the calls, as the
    synchronous handler does.
  - **Order events**: Run the specific hook before preparing `on_order_event`. The specific hook can make
    the aggregate hook ineligible.
- **Facade and lifecycle exclusion**: A Python facade method and a registry lifecycle call must hold the
  allocation guard for the full lifetime of their component reference. A check that returns a bare
  reference ends the exclusion too early. While a guard is held, competing access through the facade, a
  cloned execution algorithm wrapper, or the lifecycle registry must report busy. A Python hook runs with
  access released, so its facade calls can acquire the guard.
- **Synchronous entries**: Lifecycle hooks, `on_save` and `on_load`, the execution algorithm `execute`
  endpoint, strategy market exit, and controller commands return a result or apply an effect before they
  return. Keep these entries synchronous when invoked. Hold checked access while native author code
  borrows the component. Before a Python call or a maintenance effect that can enter Python, end component
  access and release any enclosing PyO3 receiver borrow. [Synchronous entries](#synchronous-entries)
  describes the entries that release access and the limits that remain.
- **Response and timer ordinals**: `send_response_envelope` and `TimeEventHandler::run` must enter a
  [publication scope](#publication-and-admission) before they call the bus tap and the handler, so their
  callbacks take the order of a nested publication.

## Private dispatch primitives

The actor module contains private access, admission, publication, and storage primitives.
Data and trading commands preserve [callback roots](#callback-roots-and-budgets) in synchronous and
live runtimes. Locally emitted live data, execution, and system messages and time events preserve
roots through their channels.

Backtests select queued delivery during replay and finalization, and live nodes select it during
their runs. These routes call the [shared actor-delivery operation](#shared-enforcement-points):

- The `DataActor` subscription methods, including queue-state and socket-state subscriptions.
- The default timer callbacks that `Component::register` installs for data actors and execution
  algorithms, that `Trader::add_strategy` installs for native strategies, and that Python actor and
  Python strategy registration install.
- Strategy order and position event subscriptions.
- Execution algorithm subscriptions to strategy order and position events.
- The default `DataActor` response handler.

The response handler of a Python actor or strategy reads the delivery selection itself. Under synchronous
delivery it runs the [response steps](#detached-delivery) before it returns. Under queued delivery it
queues the shared response driver.

These [synchronous entries](#synchronous-entries) access the component in steps:

- The strategy control endpoint and stop hook.
- The trader's `on_save` and `on_load` callbacks.
- Execution algorithm `execute` endpoints, and the trader's hooks that restore and clean up execution
  algorithm subscriptions.
- The controller `execute` endpoint.
- The lifecycle, state, and subscription-release functions of the component registry.
- The lifecycle, persistence, market-exit, and `request_join` methods of the Python facades.

Selecting queued delivery affects every wired route on the calling thread, including the subscriptions
of Python components. On an event route, a Python actor, strategy, or execution algorithm queues its
[detached driver](#detached-delivery) and does not run the route handler. A runtime must
finish or discard pending work before resuming synchronous publication. Otherwise a new delivery
can overtake work queued before the change. `clear_callbacks` does not reset the selection.

A runtime that selects queued delivery needs native and Python ownership support at its boundaries.
When a change adds a runtime or route, the primitives and runtime drains alone prove neither runtime
ownership safety nor native, direct, and dynamic callback parity.

### Publication and admission

A publication scope reserves an **ordinal** (a sequence number) before synchronous subscribers run. Callback reservations
sort by publication ordinal and then admission ordinal, so nested publications follow every pending
recipient of their enclosing publication.

Scopes nest and drop in stack order. Dropping a scope restores publication state without delivering
callbacks. A publication unwind latches a fatal error.

`publish_any` and the shared typed publication path enter a scope before the bus tap and synchronous
subscribers run. `try_publish_any` does the same after its initial bus-access check.
`send_response_envelope` and `TimeEventHandler::run` each enter a scope before they call the bus tap and
the handler, so the same nested-publication order applies, and a drain inside either one is a deferred
entry. Scopes preserve
reservation order across nested typed and `Any` publications. Unwinding through these paths latches
a fatal dispatch error even when no callbacks are queued or the caller subsequently catches the panic.

Publication scopes order reservations but do not admit canonical callbacks or drain them.

Admission reserves count, known storage, and a queue slot **before the caller constructs owned
captures**:

- A successful reservation accepts its capture even if another operation subsequently latches a failure.
- An unfinished reservation blocks later deliveries and teardown.
- Cancellation leaves a slot that an explicit drain or teardown releases.
- Actor reservations retain registration identity, so replacement or re-registration of the same
  allocation skips the stale handler. The skipped delivery still counts as completed against its root's budget.
- Actor reservations capture the [lifecycle generation](#shared-enforcement-points), so each handler can
  apply its maintenance and hook eligibility rules at delivery.

### Draining and progress

A drain processes at most its supplied **slot budget**, including cancelled slots. The queue has a **busy
head** when its first callback cannot acquire exclusive access to its component. This blocks later delivery.

The private boundary drain adds a stricter contract to an explicit drain. Its caller must establish
a safe delivery point:

| Explicit drain outcome      | Meaning                                                                  | Boundary drain behavior                    |
| --------------------------- | ------------------------------------------------------------------------ | ------------------------------------------ |
| Empty queue                 | No queued slots remain                                                   | Return normally                            |
| Exhausted slot budget       | Slots remain after the pass                                              | Return normally. Not a stall               |
| Deferred entry              | Publication, recursive drain, teardown, or checked access prevents entry | Report active work. Do not latch a failure |
| Unfinished head reservation | The first reservation has no capture yet                                 | Report active work. Do not latch a failure |
| Busy head                   | Exclusive component access is unavailable                                | Latch a fatal stalled-delivery error       |

Deferred entry does no work. An unfinished head reservation or busy head can occur after earlier
deliveries in the same pass. **Error results do not return a delivery count.** A busy head at a
boundary is fatal even if earlier callbacks made progress. Exhausting a slot budget, including on
cancelled slots, is not stalled delivery.

An empty queue does not imply that all retained roots have released. Ownership accounting alone is
not a reason to keep draining. The boundary drain preserves the first fatal error and leaves queued
captures owned until explicit teardown.

:::warning[Release enclosing borrows before draining]
Guard destruction only releases access. It does not drain callbacks. The caller must also end enclosing
engine, cache, and other untracked borrows before draining.
:::

#### Draining during unwind

An otherwise successful drain entered during panic unwinding latches a fatal delivery failure on exit, even
when its queue is empty. Its returned result stays successful. The failure is available through the callback
failure check and stops the next boundary drain.

### Detached delivery

A native callback holds checked access to its actor for the whole call. A Python component uses detached
delivery, which alternates two steps within one queue slot:

1. **Prepare**: Under checked access, run native maintenance and build the next owned invocation.
1. **Invoke**: With access released, run the invocation. This covers indicator updates, conversion, hook
   lookup, the hook, and destruction of the Python objects involved.

Before each preparation, delivery stops if a fatal failure is latched or the registration bound at admission
was removed or replaced. A failure that preparation latches also stops the invocation it prepared. Busy
access leaves the slot pending, and a later explicit drain resumes at the same step. A boundary drain
still latches a stalled-delivery failure on a busy head.

- **Lifecycle generation**: Each registration counts the state transitions of its actor, matched by
  allocation and not by ID. A callback binds that count at admission. After a transition, a route that
  follows the lifecycle skips its author hooks but still runs maintenance that applies in every state.
  An event that arrives while the component is stopped stays suppressed after a resume.
- **Route eligibility**: Each hook also needs the delivery eligibility of its route, such as the running
  state. Delivery reports a lifecycle change to the route and does not enforce it, because a route such
  as a historical response does not follow the running state. For queued Python data, timer, order,
  and position event hooks, argument conversion and method lookup can run Python. If either changes
  the registration or its lifecycle generation, or latches a fatal dispatch error, delivery skips the hook.
  Synchronous event delivery calls the resolved method directly. Queued historical payload hooks and
  `on_data_response`, including group completions, recheck the original registration, fatal latch,
  and request scope after conversion and lookup. An instrument list checks eligibility at its first
  hook and delivers the remaining instruments in the same step. The market-exit timer checks eligibility again
  after looking up `post_market_exit` and before calling it. The pending stop checks whether the strategy can stop before
  looking up `on_stop`.
- **Interpreter attachment**: Preparation must not attach to the Python interpreter. Attaching can run
  the finalizers of objects that were released while detached. Preparation copies the weak reference to
  the Python instance, and the invocation upgrades it. Preparation also formats the event for its log
  line when that log level is enabled, so the `Debug` implementation of a custom data type must not
  attach to the interpreter.
- **Indicator updates**: The indicators for one event run as one invocation. An indicator that changes
  the registration or lifecycle, or latches a failure, does not stop the indicators after it.
- **Accounting**: One callback is one slot and one completed delivery, whatever its number of hooks.
  Invocations are not charged to known storage.

Under queued delivery, the [shared actor-delivery operation](#shared-enforcement-points) queues a detached
driver for an event that reaches a Python actor, strategy, or execution algorithm. Each backend has one
driver type for its event routes, and historical responses share one response driver. A driver reserves
the slot before it copies the event. Delivery then depends on the route:

- **Data routes**: Log the event, update its quote, trade, or bar indicators, check the running state,
  then call the hook. An indicator error skips the hook. This covers market data, signals, custom data,
  queue and socket state, and the default timer of a strategy or execution algorithm.
- **Python strategy timer**: Before `on_time_event`, run the managed GTD expiry or market-exit check that
  the timer names. After each step the driver returns to the delivery loop. The loop checks the
  registration and lifecycle generation again, so a market exit that stops the strategy, or stops and
  resumes it, suppresses `on_time_event`.
  - **GTD expiry**: Cancel the order under checked access. The cancel publishes as the warning below
    describes.
  - **Market exit**: A check that completes the exit calls `post_market_exit` with access released. If a
    stop is pending, the driver then stops the strategy through the component registry, which calls
    `on_stop` with access released. The stop applies if the original registration is current, no fatal
    callback failure is latched, and the strategy can still stop. Degrading and resuming in
    `post_market_exit` preserves the pending stop.
- **Python actor timer**: Call `on_time_event` in every component state, as synchronous delivery does,
  unless the lifecycle generation changed after admission.
- **Order and position events**: Run the maintenance of the route, which decides whether hooks can run.
  Call the specific hook when the event has one, then the aggregate hook. The driver checks the lifecycle
  generation and the running state again before the aggregate hook, so a specific hook that stops the
  component suppresses the aggregate hook. For a position adjustment, a strategy calls no hook and an
  execution algorithm calls only `on_position_event`.
- **Historical responses**: The response driver of a Python actor or strategy holds the envelope and the
  optional callback of its request. A response follows the state of its request, not the lifecycle
  generation, so a response delivered after a stop still runs its hooks:
  1. **Payload**: Start only if the request is pending. Update the indicators for a quote, trade, or bar
     batch. Then call the typed payload hook when the envelope has one and the request state is still
     current.
  1. **Completion**: Check the request again. Mark it complete for a terminal envelope. Call
     `on_data_response` for each envelope that the request accepts, including a partial one.
  1. **Request callback**: For a terminal envelope, call the callback if the request state is still
     current. The driver keeps the callback until its delivery ends.
  1. **Groups**: While the request state is still current, deliver each completion group that became
     ready: `on_data_response`, then its callback under the same check. While held warmup bars await
     a queued replay, queue this step behind the replay instead.

  A queued response finds its request by ID at delivery. If a reset clears the request and a later request
  or group reuses its ID before the drain, the response reaches the later one. In both delivery modes,
  `request_join` and `request_group` deliver a group that is already complete before they return.
  While held warmup bars await a queued replay, the group notifies after that replay instead. A group
  that a response hook creates waits until that response ends.
- **Unsupported payloads**: If the driver of the destination backend cannot carry the payload type,
  admission logs an error and drops the event.

:::warning[Preparation still publishes]
Contingent-order handling, the restore of an expired GTD order, and the GTD expiry of a strategy timer
cancel or modify orders during preparation. Those calls publish to the strategy's own order event topic
under checked access. While that topic has a synchronous subscriber, the publication reenters the strategy
and runs its hooks. Queued delivery on that topic closes this reentry path. Other synchronous subscribers,
the bus tap, external egress, and command effects still run during preparation, and each route must
account for them.
:::

### Synchronous entries

A synchronous entry applies its effect before it returns, so delivery selection does not queue it. It
accesses the component in steps and holds no access between them. A native hook runs inside a step. A
Python hook runs after a step ends, so it can use the component.

- **Step access**: Under queued delivery, each step of an entry holds checked access. The entry reports
  a busy component as an error, which is distinct from a missing component. Under synchronous
  delivery, a step uses unchecked access, as a synchronous callback does.
  - **Allocation**: An entry keeps the allocation it found, so each step reaches the same component.
    `request_join` is the exception: each later step finds the actor by ID again.
  - **Native overrides**: A native strategy or execution algorithm runs its market-exit, stop, or
    command entry in one step through its canonical runtime path, bypassing overrides of
    `market_exit`, `stop`, and `execute` while still invoking eligible author callbacks
    (`on_market_exit`, `on_order`, and `on_order_list`).
- **Lifecycle**: A lifecycle operation applies its first transition, calls the hook, then applies the
  outcome of the hook. The component registry and the Python facades release their access to a
  Python component while its hook runs. The actor and strategy facades take the PyO3 receiver
  exclusively, as a mutating call does, and release it before the hook. The execution algorithm facade
  takes a shared receiver.
  - **Busy component**: Under queued delivery, a lifecycle call on a component whose allocation
    guard is held returns a [component access conflict](#component-access-conflicts) before its
    first transition. This applies to the registry functions, the facade methods, and a clone of an
    execution algorithm wrapper. In both delivery modes the registry functions also mark the
    component ID as borrowed for the whole operation, so a replacement registered under that ID
    stays busy.
  - **Retired request handlers**: A lifecycle operation of a data actor, and the registry function
    that releases subscriptions, destroy the handlers of the pending requests after the access of
    their last step ends, in both delivery modes. The finalizer of a Python callback then runs with
    access to the component released, after the operation completes. The subscriptions are already
    released, a subscription that the finalizer adds stays, and after a disposal the message bus of
    the component is unavailable. A registry function still holds its ID borrow at that point.
  - **Retired raw topic subscriptions**: A successful reset or disposal, a fault, and an explicit
    subscription release unsubscribe raw Python topic handlers during cleanup. After their last
    step releases component access, these operations drop the topic callable references before the
    pending request handlers. A finalizer that runs when the last reference to a topic callable
    drops can access the component. While the operation drops the topic references,
    `publish_message`, `subscribe_topic`, and `unsubscribe_topic` raise `RuntimeError` with the
    message `Component is releasing subscriptions`.
- **Persistence**: `on_save` and `on_load` of a Python actor or strategy run with access released. The
  step that prepares `on_save` takes shared access, because a save only reads the component.
  The [Redis-backed live node test](https://github.com/nautechsystems/nautilus_trader/blob/develop/python/tests/integration/test_live_node_cache.py) exercises
  trader-driven save and load during a node run. Each component reads
  its trader ID during save. On a fresh node, each writes its restored token through its cache facade
  during load and reads it back at startup.
- **Market exit**: The first step checks that the exit can start and marks it active. `on_market_exit`
  then runs. After the hook, the entry sends the cancel and close requests and sets the exit timer only
  if the exit is still active and the strategy is still running. If the hook left the strategy in
  another state, or the timer cannot be set, the entry clears the exit and drops a stop that the hook
  deferred.
- **Managed stop**: A stop that starts a market exit proceeds at once when the exit fails or when
  `on_market_exit` ends the exit, unless the hook already stopped the strategy. Otherwise it waits for
  the exit. The trader rejects a stop of a busy strategy with an error, and the Python facade raises
  it.
- **Execution algorithm commands**: The `execute` endpoint handles the command in one step. A submit
  command then calls `on_order`, or `on_order_list` for an order list. A Python algorithm that does not
  define `on_order_list` receives `on_order` for each order of the list. Each Python call runs with
  access released.
- **Controller commands**: The `execute` endpoint reads the trader handle of the controller in one
  step. It then runs the command with controller access released, before `send` returns, so the
  controller does not block a command that a hook of the first command sends. The trader borrow of
  the first command still applies: `ExitMarket` releases it before the strategy runs, but
  `StopStrategy` holds it exclusively while `on_stop` runs, so a command that this hook sends
  panics. The lifecycle calls of the command are entries of their own. Under queued delivery, the
  endpoint logs and drops a command that arrives while the controller is busy, and `send` still
  returns `Ok`.
- **Request joins**: `request_join` of a Python actor or strategy reads its registration state and ID,
  reads the reference to its Python instance, and registers the group, each in a step of its own. It
  resolves the instance between steps, because the interpreter can run a finalizer at that point. It
  then delivers each ready group as a response delivery does, with access released for
  `on_data_response` and the callback. Under queued delivery, a busy component raises `RuntimeError`
  and registers no group. The native `request_group` runs inside the access of its caller.
- **Facade methods**: Any other method of a Python actor, strategy, or execution algorithm facade
  takes access each time it reaches the component state. A method can release its access before
  it returns.
  - **Busy component**: Under queued delivery the access is checked. An access that overlaps
    another checked access to the same component, including another facade access, raises
    `RuntimeError`.
  - **Publication**: `publish_data` and `publish_signal` end their access before they publish. A
    synchronous subscriber can then call the methods of the publishing component that take a
    shared receiver. A method that takes the receiver exclusively still raises a borrow error,
    because the publishing call holds the receiver. On an actor or strategy, `start` is one.
  - **Separate state**: `publish_message` and the topic subscription methods use bus state that
    the facade stores separately, and take no access.

The last step of a market exit sends cancel and close commands under access, and a command step of an
execution algorithm can publish order events under access. Synchronous subscribers and command endpoints
run before that access ends, as the warning under [detached delivery](#detached-delivery) describes.

These limits remain:

- A facade method that sends a command or publishes an order event also holds its access while
  those endpoints and subscribers run. Under queued delivery, a raw Python subscriber cannot use
  the same component from inside that call: its facade call raises `RuntimeError`.
- A market exit does not track a hook that restarts the exit, or that stops and resumes the strategy,
  inside `on_market_exit`. The entry continues with the state that the hook leaves, so it can send its
  requests a second time or stop the strategy again. A managed `stop()` inside `post_market_exit`
  starts a second exit, which stays active after the pending stop.
- Under synchronous delivery, a route of the [shared actor-delivery operation](#shared-enforcement-points)
  holds an unchecked reference while its Python hook runs. This includes `post_market_exit` and `on_stop`
  from the timer of a Python strategy.

### Callback roots and budgets

A **root** owns the delivery budget for an incoming publication or reservation and all callback work
it causes. Publication order does not depend on which root owns the work.

- Nested publications and reservations inherit the active root.
- A publication with no active root starts one on its first callback admission or command send.
  An empty scope allocates none.
- Outside a publication scope, each admission starts a separate root unless a root is already active.

#### Delivery budget versus slot budget

Each completed delivery counts once against its root's budget. Busy attempts and cancelled slots do
not count, though cancelled slots still consume the drain's slot budget.

At the chain limit, dispatch latches a fatal runaway error before running another ready callback.
The blocked callback stays queued for explicit teardown. **A fatal error halts the whole dispatcher**,
even though roots have separate budgets.

### Retained work and cleanup

Queued slots, active scopes, and rooted command and event envelopes keep their root alive.
**An empty queue does not reset a surviving root's budget.** Processing a rooted message restores
its root for the call. Return or unwind restores the enclosing root. Resuming the root does not
consume a delivery.

#### Independent timer firings

Callback registration and causal ownership have separate lifetimes. Reusing a registered timer callback does
not reuse a firing's budget. Each independent live time-event envelope establishes its own scope before
callback lookup and invocation, even when delivery occurs inside another active scope. Retained continuations
keep their original root. Storage reuse alone does not make an unrelated event a continuation.

#### Destruction and release

A delivered capture's destructor runs with the delivery's root active, including during unwind.

The last owner releases the root and its storage charge. Externally held roots prevent teardown
until their owners release them.

### Failure cleanup

Overflow latches the first fatal failure and rejects further reservations without constructing
captures. Synchronous facade effects can finish before the runtime reports the failure at a safe
boundary. Queued slots remain owned for explicit teardown.

The teardown order is mandatory:

1. Report the fatal error before clearing resets the latch. This is the caller's responsibility.
1. End all active publication, reservation, invocation, chain, drain, and access scopes before
   teardown begins. Clearing rejects active scopes and externally retained roots.
1. Detach storage before releasing captures.
1. Release captures.

Teardown rejects destructor-driven admission throughout clearing.

#### Preparation and destructor safety

The detached driver releases checked actor access before invoking or dropping a prepared invocation.
Preparation must also avoid creating locals whose destruction could run Python while it holds access.
Destructors must not panic during an existing unwind.

## Reentrancy and dispatch diagnostics

### Component access conflicts

[ComponentAccessError](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/common/src/component.rs) describes the resource and attempted
operation when checked component-state access fails. These diagnostics also apply to synchronous paths.
They do not imply that queued delivery is selected. A conflict can result from callback reentry or from an ordinary
borrow held too long. The message does not identify the holder or its call stack.

| Variant         | Message prefix                                                              | Meaning and action                                                                |
| --------------- | --------------------------------------------------------------------------- | --------------------------------------------------------------------------------- |
| `NotRegistered` | `Cannot access {resource} during {operation}: the actor is not registered`  | Registration has not supplied the resource. Register the component before access. |
| `ReadConflict`  | `Cannot read {resource} during {operation}: it is already mutably borrowed` | Release the existing exclusive borrow before reading.                             |
| `WriteConflict` | `Cannot modify {resource} during {operation}: it is already borrowed`       | Release existing shared or exclusive borrows before mutation.                     |

Under queued delivery, a held allocation guard reports the same messages, whether the holder reads or
writes. Release that access first.

Native `try_cache_ref()` and `try_clock_mut()` return these errors. Their `cache_ref()` and
`clock_mut()` counterparts panic with the same diagnostic. See the
[native access methods](../concepts/rust.md#dataactornative-methods).

The portable Rust facades also report access conflicts:

- [CacheApi](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/common/src/cache/api.rs), with native backing, panics with the `ReadConflict`
  message and operation `cache read` on infallible read methods. `get()` returns the conflict through
  `anyhow::Result` with operation `get`. Fallible `try_*` lookups return it through the lookup error's
  `Access` variant, with the method name as the operation, such as `try_position`. Caches with a custom
  backend delegate to it instead of running these native borrow checks.
- [ClockApi](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/common/src/clock/api.rs), with native backing, panics with `ReadConflict` on
  conflicting reads. Timer and alert setters return `WriteConflict` through `anyhow::Result`. `cancel_timer()`
  and `cancel_timers()` panic on that conflict. Clock diagnostics name the attempted method. Handler-backed
  clocks delegate to their handlers instead of these native borrow checks.

Python actor signal subscription and unsubscription map a conflicting PyO3 receiver borrow to
`RuntimeError`, with resource `Python actor` and operation `subscribe_signal` or `unsubscribe_signal`.
When the receiver borrow succeeds and the allocation guard is held under queued delivery, they report
operation `a method call`, as other facade methods do. This does not cover every Python or native
access path.

To diagnose a conflict:

1. Locate the attempted operation in the traceback.
1. Trace the enclosing borrow through any synchronous publication, command dispatch, or lifecycle call.
1. End that borrow before code can reenter the same resource. In native code, read or copy the
   required state in a short scope, release the guard, then publish or dispatch.

Do not bypass borrow checks or repeatedly retry while the conflicting scope is active. Moving
callback drains requires the ownership and sequence proof in [drain boundary design](#drain-boundary-design).

Component lifecycle registry operations separately reject overlapping access with
`Component '{id}' is already mutably borrowed`. That ID-based check is distinct from both resource borrows and
the private callback allocation guards. None establishes safety for unchecked access.

Under queued delivery, these entries also report a component whose allocation guard is held. A Python
facade raises the conflict as `RuntimeError`.

- **Lifecycle and state**: A [lifecycle entry](#synchronous-entries), through the registry or a facade,
  returns `WriteConflict` with resource `component` and the operation name, such as `start` or
  `release_subscriptions`. `component_state` returns `ReadConflict` with operation `component_state`.
  The registry functions check the ID first.
- **Request joins**: The first read of `request_join` raises `ReadConflict` with resource
  `Python actor` or `Python strategy` and operation `request_join`. A later step raises
  `Cannot access actor {actor_id}` with the access failure.
- **Other facade methods**: A method that reaches the component state raises `ReadConflict` or
  `WriteConflict` with resource `Python actor`, `Python strategy`, or `Python execution algorithm`, and
  operation `a method call`.

### Callback dispatcher failures

[CallbackDispatchError](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/common/src/actor/dispatch.rs) exposes the following diagnostics.

The dispatcher retains the first fatal failure. Later boundary drains report it without delivering more
callbacks. Completed synchronous effects and callback effects are not rolled back.

| Variant              | Message                                        | Meaning and action                                                                                                                   |
| -------------------- | ---------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------ |
| `Overflow`           | `Callback storage limit exceeded`              | Callback admission or command-root allocation exceeds capacity. Inspect captures and retained work.                                  |
| `InvalidDestination` | `Invalid callback destination`                 | Checked actor delivery finds a type mismatch. Verify the registered actor type and handler destination.                              |
| `SequenceExhausted`  | `Callback publication sequence exhausted`      | The ordering counter cannot advance. Stop dispatch and follow teardown.                                                              |
| `PublicationUnwound` | `Callback publication unwound`                 | A publication scope unwinds. Inspect the original panic, even if a caller catches it.                                                |
| `DeliveryUnwound`    | `Callback delivery unwound`                    | A drain scope exits during unwind. Inspect the original panic.                                                                       |
| `RuntimeUnwound`     | `Callback runtime unwound`                     | A panic escaped backtest execution. Inspect the panic and reset or dispose of the failed engine.                                     |
| `Runaway`            | `Callback chain delivery limit exceeded`       | One root exhausts its cumulative delivery budget. Inspect feedback loops across callbacks and commands.                              |
| `Stalled`            | `Callback delivery stalled at a safe boundary` | The queue head cannot run at a declared safe boundary. Correct access ownership or boundary placement.                               |
| `Active`             | `Callback work or access is still active`      | Drain entry, an unfinished reservation, or teardown ownership prevents the operation. Release the blocking scopes or retained roots. |

`Active` is an operation rejection and does not itself latch a fatal failure. The live running loops still
exit on this error from a loop drain. The node initiates shutdown if it is running. A busy head at a safe boundary does
latch `Stalled`. Repeated draining is not a recovery strategy. An unfinished reservation can reject a drain
after earlier callbacks have run, and error results carry no delivery count.

Preserve the original failure before following [failure cleanup](#failure-cleanup). During live disposal,
`Callback dispatch failed before disposal cleanup: ...` reports the existing latch.
`Failed to clear callback dispatch during disposal: ...` reports cleanup rejection. Release externally
retained work before retrying disposal. Do not force-clear ownership or treat cleanup as rollback.

## Synchronous commands

Command ancestry depends on the context at send time:

- With an active root, commands capture it, including during callback delivery and retained-work resumption.
- Inside a publication or command-processing scope, a send starts that scope's root if needed.
- Outside those scopes and without an active root, a send carries no root. Processing then creates
  an independent root when it first admits callback work or sends a nested command.

Commands in the same drain batch do not share a root merely because they run together. Processing
and destruction restore the enclosing root on return or unwind.

### Batch and child ordering

A command drain processes the batch collected at entry, in order. Commands enqueued through a synchronous
sender by its handlers remain queued for a subsequent drain. Trading handlers can also capture deferred
children: these run depth-first, in capture order, before the next command in the collected batch. Each
child captures the root active at capture time, including a temporary nested context, rather than using
the parent's context after its handler returns. Every command, including a child, goes to the direct
endpoint it carries.

A latched callback failure stops a command drain before the next command in its collected batch. Deferred
children still run, because they complete their command. Commands that were not dispatched stay queued,
ahead of commands enqueued by the batch's handlers, until teardown discards them.

Queue and dispatch-frame borrows end before handlers run or abandoned commands are destroyed. Command
processing does not count as callback delivery and does not automatically drain callbacks.

### Panic and overflow

If a handler panics, the panic propagates. Unprocessed commands in the collected batch and pending deferred
children are destroyed under their own contexts. Newly enqueued commands stay queued. Captured roots keep
callback accounting alive and prevent explicit dispatcher teardown until those commands release them.
Abandoned commands also release their captured ownership at thread teardown.

Callback storage limits do not reject command sends. If a send needs a root and its allocation exceeds
those limits, it latches callback overflow while the command is still queued. The latch then stops the
next drain before that command. Command entries do not consume the callback retained-unit limit, and
command payloads and queue capacity are excluded from known callback storage. Each root allocation is
charged once.

:::warning[Command transport is not callback budgeting]
These limits do not bound command-queue memory or loops that generate only commands.
:::

## Live command and event channels

Live data and trading command senders capture roots only on the thread where the sender is constructed.
Construct senders on the runtime thread. Sends from other threads are independent ingress, even when another
runtime has an active root there. Dispatch envelopes carry send-safe tokens. Callback roots and accounting
stay thread-local. Processing a rooted envelope on another thread panics before dispatch.

### Dispatch and buffering

Envelopes retain ancestry through startup buffers, runner polling, and shutdown drains. Trading children
capture their own active roots and retain depth-first order. On the node's polled command path, the
execution observer runs before each matching endpoint dispatch, including children. Processing an
unrooted envelope starts an independent, lazy root scope.
This does not select queued delivery or drain callbacks automatically.

Startup buffering preserves each event's root when splitting execution batches into individual orders.
Independent batches remain independent until dispatch. Reports still drain before buffered order events,
and account events still process immediately. Node execution observation and fill bookkeeping run under
the received event's context. Event transport does not itself consume the callback delivery budget.

### Sender types and ingress

Live data, execution, and system event senders use `EventSender<T>`, an alias for `DispatchSender<T>`, with
the same `DispatchMessage<T>` envelope as commands. System commands and time events also use this sender.
Runtime binding establishes the owner thread. Events emitted synchronously on that thread inherit the active
root. Foreign-thread sends and sends without an active scope stay independent. Context does not propagate
across arbitrary spawned tasks or await points.

### System and time events

System events and commands retain their envelopes through startup buffering, polling, and shutdown. Time event
delivery restores the envelope context before resolving and invoking the callback. Timer registration does not
capture a root: scheduled firings enter independently, and reusing a callback does not share budgets between
firings. A time event sent synchronously from an active callback scope inherits that scope instead. Callback
leases, cancellation, and cleanup do not depend on the envelope context. Callback transport does not itself consume
the delivery budget.

### Standalone senders

Standalone clients can convert a plain Tokio sender into `EventSender<T>` to keep direct domain-event
receivers. That mode carries no callback context and is not used by the live runner's channel binding.
Event payloads and channel capacity remain outside callback storage accounting, as do command payloads and queues.

### Destruction across threads

| Destruction thread | Payload context                                       | Root release                                                                |
| ------------------ | ----------------------------------------------------- | --------------------------------------------------------------------------- |
| Owner thread       | Restore the message's root while dropping its payload | Release ownership on the owner thread                                       |
| Foreign thread     | Cannot resume the owner-thread context                | Release a token through a cleanup queue without accessing the owner's roots |

The owner reclaims foreign-thread releases at its next channel capture or dispatch, callback
quiescence check, or dispatcher clear. Thread teardown also releases them. Dispatch envelopes,
thread-local context registry capacity, and cleanup-queue storage remain outside callback storage limits.

## Storage limits

The private limits are:

- **Retained units**: At most 65,536. Each admitted slot counts once, including reserved, ready, cancelled, and in-flight slots.
- **Known storage**: At most 128 MiB per dispatcher thread.
- **Callback chain**: At most 1,048,576 completed deliveries per root.

These limits are defensive safety fuses, not workload-sizing recommendations. They stop excessive retention or
callback chains. They do not establish a sustainable event rate or safe process-memory budget. The limits are
internal and expose no user configuration.

The dispatcher can cache one idle slot and one root allocation. Both count toward known storage.
Only admitted slots count toward the retained-unit limit. To admit new work, the dispatcher can
evict the idle slot and the cached root if no other work retains it. A new chain can reuse the
root allocation when no other work retains it, with a fresh delivery budget.

```mermaid
flowchart TD
    Reserve[Reserve callback] --> Root[Select an active, cached, or new root]
    Root -->|Cache a new eligible root| IdleRoot[Cached root allocation]
    IdleRoot -->|Reuse with a fresh budget| Root
    Root --> Slot[Reserve a slot in the ordered queue]
    IdleSlot[Cached empty slot] -->|Reuse when eligible| Slot
    Slot -->|Commit boxed capture or cancel| Drain[Drain at a safe boundary]
    Drain -->|Completed or cancelled| Retire[Retire slot]
    Retire -->|Sole owner and no idle slot| IdleSlot
```

Admission can reuse storage when the queue is empty, the dispatcher is outside a drain, no root is
active, and the cached root, if any, has no other owners.

The first admission under queued delivery reserves queue capacity for the full retained-unit limit.
A successful clear releases pending captures and the cache. It retains the preallocated buffer
and its known storage charge for reuse on that thread.

### Included storage

Known storage includes:

- Callback values, queue slots, and visible queue capacity.
- Chain allocations.
- The caller-supplied heap charge.

Payload measurements cover accessible string and vector capacities, recursive JSON contents,
metadata entries, order-event collections, visible book entries, and option-chain entries. With
`defi`, they also cover directly owned blockchain strings. A historical response charges the length of
its failure reason, its request metadata, and its payload. A custom-data reply charges its data type. Its payload is opaque.

A historical batch view shares its backing rows. Those rows and their allocations do not count toward
the byte limit, even when a small view keeps the entire batch alive. If the remaining budget cannot
cover the envelope and its other measured storage, admission latches a fatal overflow.

Other shared storage, such as request metadata, can count toward more than one callback. Data-type
names, topics, and identifiers expose string slices, so their charges cover lengths and exclude
inaccessible spare capacity. Charges remain held while delivery is in flight.

:::warning[Not a total-process memory cap]
This accounting is not a bound on total process memory. It excludes:

- Allocator bookkeeping.
- Collection internals whose capacity is not exposed by these measurements.
- Intern-pool storage and registered actor allocations.
- Opaque custom-data payloads.
- Python object graphs and dynamic-module storage.

:::

Callers must supply the known heap charge for their capture type. The generic reservation cannot inspect
arbitrary owned fields.

## Backend compatibility

Private allocation guards reject overlapping checked access. **Unchecked access and enclosing
engine/cache borrows remain outside those guards.** Beyond the requirements below, the contract does
not guarantee parity between native, Python, and dynamic backends.

Direct and dynamic backends must preserve the same callback ordering, exclusive component access,
and lifecycle eligibility requirements. Facade effects remain synchronous. The
[plug-in boundary rules](plugins.md#boundary-rules) apply to all values crossing a dynamic-library
boundary. Callback dispatch does not implicitly transfer allocation ownership across that boundary.

Admission tickets and cleanup scopes stay framework machinery. Author fields, callback signatures, and
canonical facade APIs do not expose them.
