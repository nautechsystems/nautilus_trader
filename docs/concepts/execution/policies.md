# Execution Policies

NautilusTrader coordinates local state with trading venues across a distributed boundary. This
page defines the policies that govern order commands, order events, persistence, and reconciliation,
including their documented behavior and known limits. Use it when interpreting an order state,
implementing an execution adapter, or designing live recovery procedures.

For the component and routing model, see [Execution](index.md). For each order status and the primary state
transitions, see [Orders](../orders/index.md#order-state-flow).

## Policy summary

| Boundary                | Behavior                                                                                        | Limit                                                                                           |
| ----------------------- | ----------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------- |
| Order state             | Each applied event must satisfy the order state machine and identity checks.                    | A status alone does not identify whether venue evidence or reconciliation produced it.          |
| Command outcome         | Adapters distinguish definitive local failures, definitive venue results, and unknown outcomes. | A transport result does not necessarily prove what the venue did.                               |
| Command delivery        | The contract retries a state-changing command only when repeating the same request is safe.     | Not all adapters follow that contract, and delivery is not exactly once.                        |
| Event application       | A repeated trade ID on an order adds no quantity. A new price restates that trade's price.      | No blanket exactly-once guarantee applies across all event types or across lost retained state. |
| Persistence before send | The cache attempts to enqueue the order and resolved origin before calling the client.          | Persistence failures are logged; sending does not wait for durable storage.                     |
| Bounded recovery        | Reconciliation recovers reported order state without applying unsupported fill economics.       | Partial history does not prove historical position economics, realized PnL, or average price.   |
| Terminal policy         | Reconciliation may resolve missing or timed-out orders after configured retries.                | A policy resolution is not a venue-confirmed rejection or cancellation.                         |

## Order state

Orders are event sourced. Each order starts with `OrderInitialized`, and `OrderCore::apply` validates the
event against the order identity and appends accepted events to the order's history. It rejects invalid
state transitions. For a known `trade_id` on that order, it rejects a fill at the last recorded price.
A different price restates the trade price and updates the order's average fill price without adding quantity.

The [order state flow](../orders/index.md#order-state-flow) shows the primary lifecycle. The model also
accepts selected recovery and real-world edge cases, including fills received while a command is
pending and late fills for canceled orders. Each event page under [Events](../events/) documents its
fields and typical transition.

### Ordering

Within one live node, the runner handles each selected message branch to completion before it
selects another. This serializes kernel-side order mutation. The order appends each accepted event
in application order and does not reorder its history by event timestamp.

When several channels are ready, the runner's priority determines which it handles next. Events from
independent adapter tasks or venues can thus interleave, and event timestamps do not define a global FIFO
order. See [Dispatch priority and overload behavior](../live.md#dispatch-priority-and-overload-behavior).

### Duplicate application

NautilusTrader does not use `event_id` as a universal order-level deduplication key and does not guarantee
exactly-once application for all order events. Its narrower protections are:

- An order rejects a repeated fill at the latest recorded price for a `trade_id`. A repeated fill at a new
  price restates that trade's average price without applying quantity.
- The execution engine prevents the same `trade_id` from adding quantity to the target position again. It
  routes a price restatement to the open position's average instead.
- Fill voids use the original `trade_id` and reject duplicate, stale, conflicting, or excessive
  cumulative corrections.
- Other repeated lifecycle events must still pass the state transition. Some state-preserving
  updates and repeated pending requests are valid events and can be appended again.

These checks depend on the order and position evidence retained in the cache. Restored state keeps
its earlier trade IDs and event history available after restart. If that state and the required
venue history are absent, NautilusTrader cannot infer exactly-once application from the missing
evidence.

Reports that describe one logical fill with different trade IDs stay distinct and are subject to the normal
overfill and integrity checks.

The optional [event store](../event_sourcing.md) has a separate boundary. Its capture adapter
deduplicates repeated dispatches of one message identity within a bounded recent window, and replay
applies each stored sequence entry once. This does not make an uncommitted capture durable or make
venue delivery exactly once.

## Command outcomes

Execution commands resolve according to the evidence available:

| Evidence                 | Meaning                                                         | Result                                                                               |
| ------------------------ | --------------------------------------------------------------- | ------------------------------------------------------------------------------------ |
| Definitive local failure | Validation proves that the command was not sent.                | Emits the local failure event for the command's execution stage, when attributable.  |
| Definitive venue result  | The matching engine or venue explicitly confirms the outcome.   | Applies the corresponding accepted, updated, canceled, or rejected event.            |
| Unknown live outcome     | The command may have reached the venue, but no result is known. | Keeps the command in flight for stream updates, polling, queries, or reconciliation. |

The event depends on the command and the available evidence:

| Command                             | Event                 | Meaning                                                     |
| ----------------------------------- | --------------------- | ----------------------------------------------------------- |
| Submit or submit order list         | `OrderDenied`         | Local checks prevent submission. No `OrderSubmitted` event. |
| Submit or submit order list         | `OrderRejected`       | The submit failed or reconciliation rejected it locally.    |
| Modify                              | `OrderModifyDenied`   | Local checks prove the command was not sent.                |
| Cancel, cancel-all, or batch cancel | `OrderCancelDenied`   | Local checks prove the command was not sent.                |
| Modify                              | `OrderModifyRejected` | The sent modification definitively failed.                  |
| Cancel, cancel-all, or batch cancel | `OrderCancelRejected` | The venue or matching engine refused the command.           |

For a reconciliation event, check the [terminal event provenance](#terminal-reconciliation-provenance)
before treating a rejection as venue confirmation.

A submit command is evaluated only against eligible orders. A cached order is ineligible once it has left
`INITIALIZED` or `RELEASED`. It is also ineligible between dispatch to an execution client and application of
that client's first status event by the `ExecutionEngine`.

For an ineligible order:

- A repeated `SubmitOrder` is skipped.
- A `SubmitOrderList` naming it is denied without reaching the client. `OrderDenied`
  (`ORDER_LIST_DENIED`) applies only to the list's eligible members. The earlier submission keeps
  its lifecycle, and its later client events apply normally.

The **dispatch record is process-local**: a reset clears it, and it is absent after a restart. After restart,
a still-`INITIALIZED` dispatched order is treated like any other unrouted order until client events or a
matching venue order report resolves it.

For modify or cancel preparation, NautilusTrader emits the matching denial only when the
failure is attributable to that command and proves it was not sent. Otherwise, it logs the failure
without inventing an outcome.

A successful batch response can still contain definitive per-order failures. A whole-request failure without
per-order evidence does not prove that all child commands failed.

:::warning[Unknown live outcomes]
Transport errors, timeouts, disconnects, task cancellation, exhausted adapter request retries,
missing acknowledgements, and parse failures after transmission usually leave the venue outcome
unknown. HTTP status codes and rate limits are definitive only when venue-specific semantics prove
that the command was not accepted.
:::

An **in-flight order** is awaiting resolution:

- `SUBMITTED`: Initial submission awaiting acceptance or rejection.
- `PENDING_UPDATE`: Modification awaiting confirmation.
- `PENDING_CANCEL`: Cancellation awaiting confirmation.

### Delivery and retry limits

A request can reach a venue even when its response is lost. NautilusTrader does not guarantee
exactly-once delivery for submit, modify, or cancel commands.

#### Safety test

An adapter retries a transient failure only when a repeat is safe. A repeat is safe when it:

- Cannot apply a state change twice.
- Cannot change an order the first attempt did not name.
- Cannot report an earlier success as a rejection.

A repeat that only mints an additional short-lived session token, and does not revoke an existing
session or create a lasting credential, is safe.

Only the venue protocol can make any other repeat safe, through stable request identity and
duplicate detection, or through idempotent semantics for the same target. That guarantee must hold
for the whole retry window, including after the targeted order fills or cancels, and until any
venue deduplication clock expires.

| Request                                                                                                                                 | Repeat effect                                | Attempts                            |
| --------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------- | ----------------------------------- |
| Submit, or submit order list.                                                                                                           | Can place a second live order.               | Once, unless the safety test holds. |
| Modify.                                                                                                                                 | Can apply a second modification.             | Once, unless the safety test holds. |
| Cancel, or batch cancel by explicit ID.                                                                                                 | Second response can report a rejection.      | Once, unless the safety test holds. |
| Cancel-all.                                                                                                                             | Can cancel an order placed between attempts. | Once, unless the safety test holds. |
| Other state-changing request.                                                                                                           | Can apply that change twice.                 | Once, unless the safety test holds. |
| Session-token request that only mints an unused short-lived token, does not revoke a session, and does not create a lasting credential. | Mints another unused token.                  | On a transient failure.             |
| Read or other idempotent request.                                                                                                       | No venue state change.                       | On a transient failure.             |

When the safety test does not hold, the adapter sends the request once. The outcome stays unknown
until stream updates, queries, polling, or reconciliation resolve the same semantic command.

:::warning[Incomplete conformance]
A transient failure can send some order commands twice, including on Bybit and Kraken spot.
That list is not a complete census. The
[retry gate conformance](../../developer_guide/adapters.md#retry-gate-conformance) table records
the checked HTTP gates.
:::

#### Outcome

Whether a failure is safe to retry is separate from the venue outcome. A failure can be safe to retry while
the earlier attempt stays ambiguous. Once an attempt may have reached the venue, a later failure stays
ambiguous unless authoritative evidence resolves the same semantic command.

## Persistence before transport

Creating a client order ID, publishing `OrderInitialized`, and sending `SubmitOrder` are in-process
actions. They do not by themselves confirm durable storage.

For a submission handled by the built-in execution engine:

1. The order exists in the cache with its `ClientOrderId` and `OrderInitialized` event before the
   final execution-client call.
1. The engine selects and validates the execution client.
1. The cache attempts to enqueue the resolved order-to-client origin for persistence, then updates the
   in-memory origin index.
1. The engine calls the selected `ExecutionClient`.
1. The cache backend processes its queued writes independently of venue transport and
   acknowledgement.

Enqueue failures are logged without blocking the client call. Successful enqueue does not mean the
backing store has committed the order or origin. The built-in Redis and PostgreSQL cache backends process
these writes asynchronously. See the [cache persistence failure policy](../cache.md#persistence-failure-policy).

The final step is only the call into the adapter's `ExecutionClient`. The adapter owns the later
wire send and maps venue responses or stream updates to order events. Neither a successful client
call nor an `OrderSubmitted` event proves venue acceptance.

:::warning[Persistence gap]
A process failure can thus occur after the venue receives an order but before the local order and origin
become durable. Startup reconciliation can recover that order when the venue reports it. But incomplete venue
history can leave the node without enough evidence to reconstruct the full execution history.
:::

The optional [event store](../event_sourcing.md) also captures asynchronously and does not gate message
dispatch on durable commit. Live restart continues to use restored cache state plus venue
reconciliation.

## Reconciliation authority

The cached order event stream is the source of local derived order state. During live recovery,
adapter reports provide the venue evidence used to align that state. Reconciliation applies the
reports in order-status, fill, and position phases so position checks build on the reconciled order
and fill state.

The node restores available cache state and, when enabled, runs startup reconciliation before actors and
strategies start. A matching venue order report with the original client order ID can update a restored
`INITIALIZED` or `SUBMITTED` order with its venue identity and account, and apply reported fills once
required fill reports are available.

Startup success alone does not prove the venue returned complete history. An empty or unavailable mass
status can leave the original order unresolved when components start. See
[Failure handling](reconciliation.md#failure-handling) for the startup outcome of each mass-status response.

The application decides when to submit new orders after restart. While a submission remains unresolved:

- Hold new risk that depends on its outcome. An explicit submit with the same client order ID can
  reach the execution client again when only `INITIALIZED` survived. See [Command outcomes](#command-outcomes).
- Retain the original client order ID and match it to venue order or fill reports.
- Before sending a separate replacement, confirm from venue evidence that the original can no
  longer fill. A local terminal resolution does not establish this. See
  [Terminal reconciliation provenance](#terminal-reconciliation-provenance).
- Account for all fills when sizing the replacement. The remainder of a partially filled order can still execute.

:::info[Position reports at startup]
**During startup reconciliation, the engine aligns to an explicit position report within
reconciliation tolerances or fails closed.**

Authoritative position reports:

- An explicit open report, including quantity and direction.
- An explicit flat report.

Not evidence of a flat position:

- A missing report.
- A null quantity.
- A venue that does not publish positions.

The fill window does not decide whether the report is authoritative. See
[Missing position reports](reconciliation.md#missing-position-reports) for the runtime rule.

By default, `generate_missing_orders` is enabled. The engine generates the
orders and fills needed to align local state to the report. Disabling generation
does not allow an unresolved report through startup.

This guarantee covers reports included by the position-report and instrument
filters, with reconciliation enabled. Unresolved reports prevent actors and
strategies from starting.
:::

When a report creates an external order, the active claim for its instrument determines which
strategy manages it. Unclaimed orders use the `EXTERNAL` strategy. Cached orders keep their strategy.
To identify the original submission, match its order identifiers to venue evidence from the expected
account and execution client. Node startup fails when an order or fill report identifies a cached order
owned by a different execution client. See
[External order creation](reconciliation.md#external-order-creation) and
[Execution-client origins](reconciliation.md#execution-client-origins).

External orders and fills still participate in position tracking and portfolio calculations when
their evidence passes the same reconciliation rules. The bounded-history safeguards apply whether
or not a strategy claims the activity.

### Terminal reconciliation provenance

The `reconciliation` field identifies an event generated through reconciliation. It does not by itself
distinguish a venue status report from a local policy resolution. The local policy resolutions below apply
when submission retention does not require the order to stay unresolved. Explicit venue status reports still
reconcile retained orders:

| Evidence path                                                     | Prior status                          | Terminal event                  | Available event provenance                                                                                                        |
| ----------------------------------------------------------------- | ------------------------------------- | ------------------------------- | --------------------------------------------------------------------------------------------------------------------------------- |
| Explicit venue status report                                      | Any transition allowed by the model   | `OrderRejected`/`OrderCanceled` | `reconciliation=true`. A rejection keeps the reported reason, or `UNKNOWN` when absent. A cancellation keeps any reported reason. |
| In-flight retry exhaustion                                        | `SUBMITTED`                           | `OrderRejected`                 | `reconciliation=true`, reason `INFLIGHT_TIMEOUT`.                                                                                 |
| In-flight retry exhaustion under `ResolveLocally`                 | `PENDING_UPDATE`/`PENDING_CANCEL`     | `OrderCanceled`                 | `reconciliation=true`, reason `INFLIGHT_TIMEOUT`.                                                                                 |
| In-flight retry exhaustion under `ResolveLocally` (fully filled)  | `PENDING_UPDATE`/`PENDING_CANCEL`     | `OrderUpdated`                  | `reconciliation=true` (closes the order as `FILLED` at its confirmed quantity; carries no reason field).                          |
| Full-history order stays missing after retries and targeted query | `SUBMITTED`/`ACCEPTED`                | `OrderRejected`                 | `reconciliation=true`, reason `NOT_FOUND_AT_VENUE`.                                                                               |
| Full-history order stays missing after retries and targeted query | `PARTIALLY_FILLED` (or fully covered) | `OrderCanceled`/`OrderUpdated`  | `reconciliation=true`, `reason=None` (`OrderUpdated` closes as `FILLED` when confirmed quantity is already covered).              |

The `submission_recovery_policy` setting defaults to `SubmissionRecoveryPolicy::RetainUnresolved`. Orders that
have never been accepted keep their unacknowledged state after recovery exhaustion, including a pending cancel
or update. Select `SubmissionRecoveryPolicy::ResolveLocally` to close these orders through the local resolution
rules above. The Polymarket client requires retention even when local resolution is selected.

For these retained orders, automatic per-order recovery queries stop, but later venue events and
reports can still resolve the order.

`RetainUnresolved` also keeps an already accepted order open when a pending cancel or update exhausts
its in-flight retries. The order receives `OrderCancelRejected` or `OrderModifyRejected` with
`reconciliation=true` and reason `INFLIGHT_TIMEOUT`, and returns to its status before the command,
or to the `TRIGGERED` or `PARTIALLY_FILLED` status it reached while the command was pending.
These rejections do not prove that the venue refused the command; later venue events and reports can
still close or amend the order. Client-required retention does not change this rule. Already accepted
orders continue to use the missing-order rules above, which leave a `TRIGGERED` order open.

Under `RetainUnresolved`, no order closes on a timeout alone. The remaining local resolutions are the
missing-order rows. They require repeated omissions from the bulk query in full-history mode and a
successful targeted lookup with no report from any responsible client. In either mode, the check
skips missing orders whose last update predates `open_check_lookback_mins`. It issues a warning and
leaves their status unchanged.

:::warning[Local terminal state is not venue confirmation]
The first row is backed by an explicit venue status. The remaining rows restore a terminal local
state after an operator-configured retry policy expires. They do not prove that the venue rejected
the submit or canceled the working order.
:::

`OrderCanceled.reason` can carry a venue-reported cancellation reason or `INFLIGHT_TIMEOUT`. The
full-history missing-order cancellation leaves it unset, so the event alone cannot distinguish that local
resolution from a venue-reported cancellation. Consumers that require the distinction must preserve the
associated reconciliation inputs and operational logs. The optional event store captures raw venue reports
when enabled, but no `OrderCanceled` field identifies the missing-order policy.

See [Runtime checks](reconciliation.md#runtime-checks) for query coordination, recent-order
protection, and missing-order behavior.

## Related guides

- [Execution](index.md): Component roles, routing, OMS behavior, and risk checks.
- [Execution algorithms](algorithms.md): TWAP, SPLIT, custom algorithms, and spawned orders.
- [Orders](../orders/): Order types, statuses, and the primary state flow.
- [Events](../events/): Event fields, dispatch, and order-to-position effects.
- [Execution reconciliation](reconciliation.md): Startup recovery, continuous checks, and
  reconciliation invariants.
- [Live trading](../live.md): Node lifecycle, dispatch policy, metrics, and shutdown.
- [Configure a live trading node](../../how_to/configure_live_trading.md): Live execution settings.
