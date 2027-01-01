# Interactive Brokers order meanings

`order_meaning` in [`order_meaning.rs`](../order_meaning.rs) says
what a frame TWS sent about an order means, as an
`OrderMeaning`. A frame is a
notice, an `OrderStatus`, or a row of an open-orders or completed-orders reply. A frame's code or
status often does not settle the order: a 201 rejects a new order and also refuses a change to a
working one, a 161 follows a cancel that ended the order as well as one that changed nothing, and
an `Inactive` status is a rejection, a hold for a locate, or neither yet known. The caller passes an
`OrderContext`: the last
status TWS sent for the order, and the request of its own that is still open. For a cancel code
the function calls `Notice::cancel_reply` and adds the meanings that need the
context.

This is a classifier, not a machine: it has no state, and the tables have no next state. A row
claims a definite meaning only for what a recording shows. It covers the product of its columns,
and the evidence says which combinations the recordings show. Every other combination of a listed
code or status is `Unsettled`: the caller reads the order lists, which costs one look-up, where a
wrong definite meaning treats a live order as dead or a dead one as live. A caller that already
holds a terminal meaning keeps it: an `Unsettled` frame after `Filled`, `Cancelled`, or `Rejected`
does not reopen the order, and neither does an `Inactive` status that follows a 201. A definite meaning for a combination no recording shows is its own row,
marked `ASSUMED` with a probe. A test runs every listed code and status, and a sample of other
codes, against every last status and every pending request, and fails when a combination meets no
row or more than one, or when the function returns another meaning than the row (tables in
[`tests.rs`](tests.rs)). An example of each row is tested, and tests walk sequences of frames for a
plain fill, a rejection, a warning before the first status, a refused new order, a cancel, a
discarded held order, a refused and an accepted modify, a modify replaced by a cancel, a
reconnecting caller, and an exercise. They keep the context with a caller that follows the rules
below; one of them, a 201 before the `Inactive` status, walks an order of arrival no recording
shows. A row that rests on no recording and cannot be forced, the 201 for a working order with
nothing pending and the 135, logs `spec gap: order frames` when it meets a frame, so a log shows
the next recording.

**Pending request**: an order has one pending slot, and a request the caller sends replaces the open
one. A notice refuses a request when `order_meaning` answers it with `ModifyRefused` or
`CancelRefused`. A request is open from the moment the caller sends it.

- `Place` (a new order, or an exercise): until the first status for the order, or the first notice
  for it, arrives. A status that follows a notice finds nothing pending.
- `Modify`: until a notice refuses it, a `Cancelled`, `ApiCancelled` or `Inactive` status arrives,
  the first notice after a `Filled` status arrives, or the caller sends another request. An accepted
  modify draws no positive answer, and a status that echoes it proves nothing: TWS refused modifies
  with a 201 after echoing statuses and after `Filled`
  ("Refused modifies leave the order working" in rust-ibapi's `docs/wire-facts/orders.md`). A caller can
  end `Modify` after a bounded wait of its choosing: a late refusal then reads `Unsettled`. The probe
  on the delay between a modify's echoed status and its refusal will size that wait. A status or row that a pending modify
  cannot change gets its meaning with `Modify` pending too, and each such row without a recording is
  marked `ASSUMED`.
- `Cancel`: until a `Filled`, `Cancelled` or `ApiCancelled` status arrives, a notice refuses it, or the
  caller sends another request. A 202 or a 161 that follows the terminal status finds nothing pending.
  A cancel sent after a modify replaces the modify in the slot, and a modify sent after a cancel
  leaves the cancel there, so the table cannot see the modify. A 201, a 388, or a 104 for a working
  order with a `Cancel` pending is `Unsettled` here. The adapter refuses the modify with that notice
  and reads no order list; the cancel's own answer settles the cancel. On paper TWS, 2026-11-30, a 201 for a
  modify followed by a cancel came with `Cancelled` and a 202 after it, and never refused the cancel;
  when the cancel went out before the 201, TWS delivered the 201 on the cancel's request. The 388 and
  the 104 are recorded in
  [A 388 or 104 for a modify behind a cancel](#a-388-or-104-for-a-modify-behind-a-cancel).

In the Last status column, working means `PendingSubmit`, `PreSubmitted`, or `Submitted`.

**Not an input**: TWS's link to IB. No recorded row changes with it. Two rows were recorded
with the link lost and read the same: a held order's discard, and a 10147 for an order placed
after the 1100 ("Orders TWS names in 1104" and "Held orders: listings, cancel sequence, other
clients, release" in rust-ibapi's `docs/wire-facts/orders.md`). `ApiCancelled` for an order
cancelled before creation is recorded only with the link up ("Orders TWS never acknowledges:
`ApiPending` and `ApiCancelled` with perm id 0").

**Not proof of an end**: `ApiCancelled` for an order last listed `ApiPending` reads `Unsettled`. On
paper TWS, 2026-12-28, orders that answered a cancel this way with perm ID 0 were later listed working
with a permanent ID. The adapter keeps such an order open.

**Silence**: TWS sends no frame for these orders, and the function reads no absence.

- A held order (`transmit` false) sends nothing and is in no order list. Its cancel draws
  `Cancelled`, a 202 with a discard, and a 161
  ("Held orders" in rust-ibapi's `docs/wire-facts/orders.md`).
  What a missing row means depends on when the caller read the lists, so the caller decides.
- An order a 1104 names was never created when it was placed before the 1100, and was rejected with
  200 or created at the restore when placed after it
  ("Orders TWS names in 1104" in rust-ibapi's `docs/wire-facts/orders.md`). Pass the 1104 only
  for an order it names: the notice carries the ids in its text and nowhere else.
- A 355, a 10242, or a 10318 arrives under request id 0 and names no order. Pass it to an order only when the
  caller has exactly one request pending across all its orders and that request is a `Modify`;
  otherwise it cannot be attributed, and the caller reads the order lists. A modify can stay pending
  for hours after TWS accepted it, so a 355 for a newly placed order would otherwise read as a
  refusal of the old modify.

- A zero-permanent-ID `openOrder` on a shared raw route can confirm the only in-flight modify
  when its terms match the request. If a sibling's echo has the same account, instrument, API
  route, order reference, and terms, the adapter can attribute it to the modified order. Whether
  TWS sends this sequence remains unverified.

**Texts**: three rows read the English text of a notice (the 202 reason, the 10148 state, and the
`Warning:` line of a 399). A text that nearly matches, such as `state:PendingCancel` with no space,
is a combination no recording shows, and is `Unsettled`. The 202 row reads the discard as
`Notice::cancel_reply` does, in any case. A 161 after a `Cancelled` status gives
`discarded: true`: every recorded 161 after a `Cancelled` status followed a 202 that named a
discard. The 321 row rests on a Gateway recording. A TWS set to another language is not probed.

## Notices

| Row                                                | Notice                                                                           | Text                                                        | Last status                                                                            | Pending       | Meaning                                                      | Evidence                                                                                                                                                                                                                                                                                                                         |
| -------------------------------------------------- | -------------------------------------------------------------------------------- | ----------------------------------------------------------- | -------------------------------------------------------------------------------------- | ------------- | ------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1104 before any status                             | 1104                                                                             | any                                                         | none                                                                                   | none, `Place` | `AwaitingCreation`                                           | orders.md: Orders TWS names in 1104                                                                                                                                                                                                                                                                                              |
| 1104 after ApiPending                              | 1104                                                                             | any                                                         | `ApiPending`                                                                           | none          | `AwaitingCreation`                                           | orders.md: Orders TWS names in 1104                                                                                                                                                                                                                                                                                              |
| 200 before creation                                | 200                                                                              | any                                                         | none                                                                                   | none, `Place` | `Rejected { created: false }`                                | orders.md: Modify and directed routing refusals<br>orders.md: Orders TWS names in 1104                                                                                                                                                                                                                                           |
| refused at entry                                   | 110, 10244, 10317                                                                | any                                                         | none                                                                                   | `Place`       | `Rejected { created: false }`                                | orders.md: Order rejections outside the 200-399 band                                                                                                                                                                                                                                                                             |
| refused at entry, lot size and fractional quantity | 388, 10243, 10318                                                                | any                                                         | none                                                                                   | `Place`       | `Rejected { created: false }`                                | orders.md: Orders TWS discards (461 and 10311)<br>orders.md: Refused modifies leave the order working<br>ASSUMED: [A 388, 10243 or 10318 refusal of a new order](#a-388-10243-or-10318-refusal-of-a-new-order)                                                                                                                   |
| 388 on a change to a working order                 | 388                                                                              | any                                                         | working                                                                                | `Modify`      | `ModifyRefused { finished: false }`                          | ASSUMED: [A 388 on a modify of a working order](#a-388-on-a-modify-of-a-working-order)                                                                                                                                                                                                                                           |
| duplicate id on a new order                        | 103                                                                              | any                                                         | none                                                                                   | `Place`       | `Rejected { created: false }`                                | orders.md: Order rejections outside the 200-399 band                                                                                                                                                                                                                                                                             |
| duplicate id on a change                           | 103                                                                              | any                                                         | none                                                                                   | `Modify`      | `ModifyRefused { finished: false }`                          | orders.md: Refused modifies leave the order working<br>orders.md: Refused modifies from a new connection                                                                                                                                                                                                                         |
| discarded at entry                                 | 461, 10311                                                                       | any                                                         | none                                                                                   | `Place`       | `Rejected { created: true }`                                 | orders.md: Orders TWS discards (461 and 10311)                                                                                                                                                                                                                                                                                   |
| 201 after Inactive                                 | 201                                                                              | any                                                         | `Inactive`                                                                             | none          | `Rejected { created: true }`                                 | orders.md: Order rejected with 201: events and listings<br>orders.md: OCA groups                                                                                                                                                                                                                                                 |
| 201 or 321 on a change to a working order          | 201, 321                                                                         | any                                                         | working                                                                                | `Modify`      | `ModifyRefused { finished: false }`                          | orders.md: Refused modifies leave the order working                                                                                                                                                                                                                                                                              |
| 201 after Filled                                   | 201                                                                              | any                                                         | `Filled`                                                                               | `Modify`      | `ModifyRefused { finished: true }`                           | orders.md: Refused modifies leave the order working                                                                                                                                                                                                                                                                              |
| 201 on a working order with nothing pending        | 201                                                                              | any                                                         | working                                                                                | none          | `Unsettled`                                                  | ASSUMED: [A 201 for a working order with no request of the caller pending](#a-201-for-a-working-order-with-no-request-of-the-caller-pending)                                                                                                                                                                                     |
| 201 before any status                              | 201                                                                              | any                                                         | none                                                                                   | `Place`       | `Rejected { created: true }`                                 | ASSUMED: [A 201 that arrives before any status for the order](#a-201-that-arrives-before-any-status-for-the-order)                                                                                                                                                                                                               |
| 321 on a new order (IB Gateway)                    | 321                                                                              | any                                                         | none                                                                                   | `Place`       | `Rejected { created: false }`                                | orders.md: `adjusted_order_type` and `delta_neutral_order_type` echo                                                                                                                                                                                                                                                             |
| 104 on a change                                    | 104                                                                              | any                                                         | `Filled`, `Cancelled`                                                                  | `Modify`      | `ModifyRefused { finished: true }`                           | orders.md: Refused modifies leave the order working                                                                                                                                                                                                                                                                              |
| 104 on a change of an Inactive order               | 104                                                                              | any                                                         | `Inactive`                                                                             | `Modify`      | `ModifyRefused { finished: true }`                           | ASSUMED: [A 104 for a modify of an Inactive order](#a-104-for-a-modify-of-an-inactive-order)                                                                                                                                                                                                                                     |
| change refused, order working                      | 105, 329, 434, 10067, 10241                                                      | any                                                         | working                                                                                | `Modify`      | `ModifyRefused { finished: false }`                          | orders.md: Refused modifies leave the order working                                                                                                                                                                                                                                                                              |
| change refused under request id 0                  | 355, 10242                                                                       | any                                                         | working                                                                                | `Modify`      | `ModifyRefused { finished: false }`                          | orders.md: Refused modifies leave the order working                                                                                                                                                                                                                                                                              |
| change refused under request id 0, 10318           | 10318                                                                            | any                                                         | working                                                                                | `Modify`      | `ModifyRefused { finished: false }`                          | orders.md: Refused modifies leave the order working<br>ASSUMED: [A 10318 under the order's own id with a modify pending](#a-10318-under-the-orders-own-id-with-a-modify-pending)                                                                                                                                                 |
| 202 with a discard                                 | 202                                                                              | the reason contains `discarded`, in any case                | `Cancelled`                                                                            | none          | `Cancelled { discarded: true }`                              | orders.md: Held orders: listings, cancel sequence, other clients, release<br>orders.md: Orders TWS discards (461 and 10311)                                                                                                                                                                                                      |
| 202 with an empty reason                           | 202                                                                              | the reason is empty                                         | `Cancelled`                                                                            | none          | `Cancelled { discarded: false }`                             | orders.md: 202 follows its own connection's `Cancelled`<br>orders.md: 161 after a discard, and a cancel while one is in flight                                                                                                                                                                                                   |
| 10147 for an order TWS never created               | 10147                                                                            | any                                                         | none, `ApiPending`                                                                     | `Cancel`      | `CancelRefused(NotFound)`                                    | orders.md: Cancel refusals<br>orders.md: Orders TWS names in 1104<br>orders.md: Held orders: listings, cancel sequence, other clients, release                                                                                                                                                                                   |
| 10147 after a status                               | 10147                                                                            | any                                                         | working, `PendingCancel`, `Filled`, `Cancelled`, `Inactive`, `ApiCancelled` or unknown | `Cancel`      | `CancelRefused(NotFound)`                                    | orders.md: Non-US orders outside and during the trading session<br>orders.md: Cancel from a new connection of an order finished on an earlier one<br>ASSUMED: [Cancel from a new connection an order finished on an earlier one, on IB Gateway](#cancel-from-a-new-connection-an-order-finished-on-an-earlier-one-on-ib-gateway) |
| 10148 for a cancel in flight                       | 10148                                                                            | the state is `PendingCancel`                                | working, `PendingCancel`                                                               | `Cancel`      | `CancelInFlight`                                             | orders.md: 161 after a discard, and a cancel while one is in flight                                                                                                                                                                                                                                                              |
| 10148 for a filled order                           | 10148                                                                            | the state is `Filled`                                       | `Filled`                                                                               | `Cancel`      | `CancelRefused(InState { state: Some(Filled) })`             | orders.md: Cancel refusals                                                                                                                                                                                                                                                                                                       |
| 10148 for a filled order, no status known          | 10148                                                                            | the state is `Filled`                                       | none                                                                                   | `Cancel`      | `CancelRefused(InState { state: Some(Filled) })`             | orders.md: Cancel from a new connection of an order finished on an earlier one<br>ASSUMED: [Cancel from a new connection an order finished on an earlier one, on IB Gateway](#cancel-from-a-new-connection-an-order-finished-on-an-earlier-one-on-ib-gateway)                                                                    |
| 10148 for a cancelled order                        | 10148                                                                            | the state is `Cancelled`                                    | none, `Cancelled`                                                                      | `Cancel`      | `CancelRefused(InState { state: Some(Cancelled) })`          | orders.md: Held orders: listings, cancel sequence, other clients, release<br>orders.md: Cancel from a new connection of an order finished on an earlier one                                                                                                                                                                      |
| 10148 with an unknown or missing state             | 10148                                                                            | the text names no state, or one that is not an order status | any                                                                                    | `Cancel`      | `CancelRefused(InState { state })`, the state the text names | LIBRARY: a state ibapi does not know is kept as Unknown, and a text with no state names none                                                                                                                                                                                                                                     |
| 161 after Cancelled                                | 161                                                                              | any                                                         | `Cancelled`                                                                            | none          | `Cancelled { discarded: true }`                              | orders.md: Held orders: listings, cancel sequence, other clients, release<br>orders.md: Orders TWS discards (461 and 10311)                                                                                                                                                                                                      |
| 399 with a Warning line                            | 399                                                                              | a line starts with `Warning:`                               | none                                                                                   | `Place`       | `Advisory`                                                   | orders.md: Non-US orders outside and during the trading session                                                                                                                                                                                                                                                                  |
| 399 otherwise                                      | 399                                                                              | no line starts with `Warning:`                              | any                                                                                    | any           | `Unsettled`                                                  | orders.md: Cash quantity                                                                                                                                                                                                                                                                                                         |
| 10349 on an exercise_options request               | 10349                                                                            | any                                                         | none                                                                                   | `Place`       | `Advisory`                                                   | orders.md: `exercise_options` replies                                                                                                                                                                                                                                                                                            |
| 2109                                               | 2109                                                                             | any                                                         | any                                                                                    | any           | `Advisory`                                                   | orders.md: `outside_rth` draws 2109 where TWS ignores it                                                                                                                                                                                                                                                                         |
| 404                                                | 404                                                                              | any                                                         | any                                                                                    | any           | `Working { hold: Some(Locate) }`                             | orders.md: Short sales: locate hold and `not available for short sale`                                                                                                                                                                                                                                                           |
| 135                                                | 135                                                                              | any                                                         | any                                                                                    | any           | `Unsettled`                                                  | ASSUMED: [A 135 for an order id TWS does not know](#a-135-for-an-order-id-tws-does-not-know)                                                                                                                                                                                                                                     |
| a listed code in another context                   | a code of a row above                                                            | any                                                         | any                                                                                    | any           | `Unsettled`                                                  | LIBRARY: no recording shows this combination, so it settles nothing; read the order lists                                                                                                                                                                                                                                        |
| another code of the order or error categories      | another code, category OrderRejection, OrderChangeRejection, RequestError, Error | any                                                         | any                                                                                    | any           | `Unsettled`                                                  | LIBRARY: a code no row lists proves nothing about an order                                                                                                                                                                                                                                                                       |
| another code of no order category                  | another code, category Cancellation, Warning, SystemMessage, DataAdvisory        | any                                                         | any                                                                                    | any           | none: not about an order                                     | LIBRARY: connectivity, data farm and data advisory notices concern no order                                                                                                                                                                                                                                                      |

### Gateway evidence

| Notice or status          | Paper IB Gateway 226 observation                                                     | Source                   |
| ------------------------- | ------------------------------------------------------------------------------------ | ------------------------ |
| 388 on modify             | The order's own ID carried 388. The order stayed `PreSubmitted` at its old quantity. | [Modify refusals][1395]  |
| `Filled` during cancel    | Three of four cancels drew `Filled` without a notice. The fourth also drew 10148.    | [Cancel overtaken][1395] |
| 10148 for a filled order  | A new connection using the same client ID received 10148 with `state: Filled`.       | [New connection][1397]   |
| 202 on cancel             | `Cancelled` preceded 202 with an empty reason after a valid modify.                  | [Cancel sequence][1416]  |
| 10148 for a second cancel | Another cancel on the same connection returned 10148 with `state: Cancelled`.        | [Cancel sequence][1416]  |

The pinned [modify refusals], [new-connection refusals], and [cancel races] describe the
recordings. The 388 probe used a `PreSubmitted` order. The `Submitted` case remains an
[assumption](#a-388-on-a-modify-of-a-working-order).

[1395]: https://github.com/wboayue/rust-ibapi/pull/1395
[1397]: https://github.com/wboayue/rust-ibapi/pull/1397
[1416]: https://github.com/wboayue/rust-ibapi/pull/1416
[modify refusals]: https://github.com/wboayue/rust-ibapi/blob/9a615b5b11de761882fcf5c7ab695d08b6fe7d65/docs/wire-facts/orders.md#refused-modifies-leave-the-order-working
[new-connection refusals]: https://github.com/wboayue/rust-ibapi/blob/9a615b5b11de761882fcf5c7ab695d08b6fe7d65/docs/wire-facts/orders.md#refused-modifies-from-a-new-connection
[cancel races]: https://github.com/wboayue/rust-ibapi/blob/9a615b5b11de761882fcf5c7ab695d08b6fe7d65/docs/wire-facts/orders.md#a-fill-overtakes-a-cancel

## Statuses

An `OrderStatus` frame carries the status, `why_held`, and `filled`. Recorded `why_held` values are
the empty text (every status on a recorded order that works, a cancelled order, and a short sale off
hours), `trigger` (a simulated trailing order, `PreSubmitted`), and `child` (a bracket child,
`PreSubmitted`); `locate` is IB's documented value and was never recorded. A `why_held` must match
a recorded value whole: `Trigger`, `trigger,locate`, or any other text is `Unsettled`. Nothing
recorded shows a status with `filled` above 0 except the rows that list it. An `Inactive` status
alone is `Inactive`: a recorded rejection is a 201 that accompanies it (4 to 19 ms apart), the
notice rows turn the 201 into a rejection, and a locate hold carried an empty `why_held` when it was
recorded on 2026-11-30 (a 404 and a `Submitted` status; see "Short sales: locate hold and `not available for short
sale`" in rust-ibapi's `docs/wire-facts/orders.md`). A cancel the
caller did not send is recorded: an OCA group cancels its members, and TWS cancels the rest of an
order sized in cash.

Not seen on paper TWS on 2026-11-30 (not yet in the pinned wire facts), with the rules kept as
defensive readings: a `Filled` status as the first frame of an order (0 of 252 orders; the first
frame was an open-order frame in `PreSubmitted`, `Submitted`, `PendingCancel`, or `Inactive`, or
an `ApiCancelled` status when a cancel reached TWS first), and a 161 for a cancel of a filled order
(0 of 205 cancels, which drew 10148 "state: Filled"). A `Cancelled` status with nothing filled
arrived 1 ms after `Filled` once; the order stays filled.

| Row                                          | Status                      | `why_held` | Filled    | Last status                 | Pending        | Meaning                                  | Evidence                                                                                                                                                                                                                                          |
| -------------------------------------------- | --------------------------- | ---------- | --------- | --------------------------- | -------------- | ---------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| ApiPending                                   | `ApiPending`                | empty      | nothing   | none                        | `Place`        | `AwaitingCreation`                       | orders.md: Orders TWS names in 1104                                                                                                                                                                                                               |
| PendingSubmit, first status                  | `PendingSubmit`             | empty      | nothing   | none                        | `Place`        | `Working { hold: Some(Unacknowledged) }` | orders.md: Option orders acknowledged late                                                                                                                                                                                                        |
| PendingSubmit after a change                 | `PendingSubmit`             | empty      | any       | working                     | `Modify`       | `Working { hold: Some(Unacknowledged) }` | orders.md: Refused modifies leave the order working                                                                                                                                                                                               |
| PreSubmitted or Submitted, first status      | `PreSubmitted`, `Submitted` | empty      | any       | none                        | none, `Place`  | `Working { hold: None }`                 | orders.md: A fill overtakes a cancel<br>orders.md: Non-US orders outside and during the trading session<br>orders.md: `why_held` values<br>orders.md: Cash quantity                                                                               |
| PreSubmitted or Submitted after a status     | `PreSubmitted`, `Submitted` | empty      | any       | working                     | none, `Modify` | `Working { hold: None }`                 | orders.md: Non-US orders outside and during the trading session<br>orders.md: Refused modifies leave the order working<br>orders.md: Frames after an accepted modify<br>orders.md: Cash quantity                                                  |
| PreSubmitted or Submitted after ApiPending   | `PreSubmitted`, `Submitted` | empty      | nothing   | `ApiPending`                | none           | `Working { hold: None }`                 | orders.md: Orders TWS names in 1104<br>ASSUMED: [A status after ApiPending for an order created at the restore of an outage](#a-status-after-apipending-for-an-order-created-at-the-restore-of-an-outage)                                         |
| PreSubmitted, trigger, first status          | `PreSubmitted`              | `trigger`  | nothing   | none                        | none, `Place`  | `Working { hold: Some(Trigger) }`        | orders.md: `why_held` values                                                                                                                                                                                                                      |
| PreSubmitted, trigger, after a status        | `PreSubmitted`              | `trigger`  | nothing   | working                     | none           | `Working { hold: Some(Trigger) }`        | orders.md: `why_held` values                                                                                                                                                                                                                      |
| PreSubmitted, trigger, change pending        | `PreSubmitted`              | `trigger`  | nothing   | working                     | `Modify`       | `Working { hold: Some(Trigger) }`        | ASSUMED: [Statuses and listed rows of an order with an accepted modify](#statuses-and-listed-rows-of-an-order-with-an-accepted-modify)                                                                                                            |
| PreSubmitted, child                          | `PreSubmitted`              | `child`    | nothing   | none                        | `Place`        | `Working { hold: Some(Child) }`          | orders.md: Bracket child quantity follows the parent                                                                                                                                                                                              |
| PendingCancel after a status                 | `PendingCancel`             | empty      | any       | working                     | none, `Cancel` | `CancelInFlight`                         | orders.md: Option orders acknowledged late<br>orders.md: Cash quantity<br>orders.md: OCA groups                                                                                                                                                   |
| PendingCancel after a status, change pending | `PendingCancel`             | empty      | any       | working                     | `Modify`       | `CancelInFlight`                         | ASSUMED: [Statuses and listed rows of an order with an accepted modify](#statuses-and-listed-rows-of-an-order-with-an-accepted-modify)                                                                                                            |
| PendingCancel, first status                  | `PendingCancel`             | empty      | any       | none                        | `Cancel`       | `CancelInFlight`                         | orders.md: A fill overtakes a cancel                                                                                                                                                                                                              |
| Filled from working                          | `Filled`                    | empty      | something | working                     | none, `Modify` | `Filled`                                 | orders.md: Refused modifies leave the order working<br>orders.md: `exercise_options` replies<br>orders.md: Commission report timing and values<br>orders.md: Completed order `totalQuantity` is the unfilled quantity<br>orders.md: Cash quantity |
| Filled from working, cancel pending          | `Filled`                    | empty      | something | working                     | `Cancel`       | `Filled`                                 | orders.md: A fill overtakes a cancel                                                                                                                                                                                                              |
| Filled from PendingCancel                    | `Filled`                    | empty      | something | `PendingCancel`             | none, `Cancel` | `Filled`                                 | orders.md: A fill overtakes a cancel<br>orders.md: Cash quantity                                                                                                                                                                                  |
| Filled from PendingCancel, change pending    | `Filled`                    | empty      | something | `PendingCancel`             | `Modify`       | `Filled`                                 | ASSUMED: [Statuses and listed rows of an order with an accepted modify](#statuses-and-listed-rows-of-an-order-with-an-accepted-modify)                                                                                                            |
| Cancelled from working                       | `Cancelled`                 | empty      | any       | working                     | `Cancel`       | `Cancelled { discarded: false }`         | orders.md: 202 follows its own connection's `Cancelled`<br>orders.md: Refused modifies leave the order working                                                                                                                                    |
| Cancelled from PendingCancel                 | `Cancelled`                 | empty      | any       | `PendingCancel`             | none, `Cancel` | `Cancelled { discarded: false }`         | orders.md: Option orders acknowledged late<br>orders.md: OCA groups                                                                                                                                                                               |
| Cancelled from PendingCancel, change pending | `Cancelled`                 | empty      | any       | `PendingCancel`             | `Modify`       | `Cancelled { discarded: false }`         | ASSUMED: [Statuses and listed rows of an order with an accepted modify](#statuses-and-listed-rows-of-an-order-with-an-accepted-modify)                                                                                                            |
| ApiCancelled                                 | `ApiCancelled`              | empty      | nothing   | none                        | `Cancel`       | `Cancelled { discarded: false }`         | orders.md: Orders TWS never acknowledges: `ApiPending` and `ApiCancelled` with perm id 0                                                                                                                                                          |
| Inactive, first status                       | `Inactive`                  | empty      | nothing   | none                        | none, `Place`  | `Inactive`                               | orders.md: Order rejected with 201: events and listings<br>orders.md: OCA groups<br>orders.md: `exercise_options` replies                                                                                                                         |
| Inactive after a status                      | `Inactive`                  | empty      | nothing   | working                     | none           | `Inactive`                               | orders.md: Order rejected with 201: events and listings                                                                                                                                                                                           |
| Inactive, locate                             | `Inactive`                  | `locate`   | nothing   | none, `ApiPending`, working | any            | `Working { hold: Some(Locate) }`         | ASSUMED: [An Inactive short sale held for a locate](#an-inactive-short-sale-held-for-a-locate)                                                                                                                                                    |
| Inactive after a refused modify              | `Inactive`                  | empty      | any       | working                     | `Modify`       | `Unsettled`                              | ASSUMED: [An Inactive status after a refused modify of a working order](#an-inactive-status-after-a-refused-modify-of-a-working-order)                                                                                                            |
| a status ibapi does not model                | `Unknown`                   | any        | any       | any                         | any            | `Unmodeled`                              | LIBRARY: a status string this version of ibapi does not model                                                                                                                                                                                     |
| another combination                          | any                         | any        | any       | any                         | any            | `Unsettled`                              | LIBRARY: no recording shows this combination, so it settles nothing; read the order lists                                                                                                                                                         |

## Listed rows

A row of an open-orders or completed-orders reply carries the status, the quantity filled, and, on a
completed row, `completed_status` text. It carries no `why_held`.

- **Open rows**: TWS follows each open row with the order's `OrderStatus`, in the same reply and when it
  lists the open orders at connect ("Overlapping open-order requests" in rust-ibapi's `docs/wire-facts/orders.md`,
  "`auto_open_orders` draws no reply" in rust-ibapi's `docs/wire-facts/orders.md`: a
  `reqAllOpenOrders` reply drew an order, its status and an end marker, and at connect TWS sent the
  resting order, its status and an `OpenOrderEnd`), and the status carries the `why_held`. Pass that status to `order_meaning` too. A caller that reconnects
  has no last status, and the status that follows the row meets the first-status rows of the status
  table. An open row alone, with no status known, says the order is listed and not whether it is
  held, so it is `Unsettled`. In the Its `why_held` column, the `why_held` of the last status.
- **Completed rows**: a completed row is final, so the rows ignore the last status and the pending
  request, and a completed row no row reads is `Finished`, never `Unsettled`. A completed row cancelled
  by the trader or by the system, or rejected by the system, is read from its `completed_status`. The
  rejection text is recorded on this project's paper TWS for every order a 201 rejected, 21 of them
  in a crypto run ("Crypto orders on PAXOS" in rust-ibapi's `docs/wire-facts/orders.md`).
- **Open `Inactive` row**: the 201 recording lists the order in one poll that the recording says may
  have shown frames pushed to the client rather than rows of a reply.

| Row                                                   | Listing   | Status                      | `completed_status`                                   | Filled    | Last status   | Its `why_held`           | Pending  | Meaning                                  | Evidence                                                                                                                                        |
| ----------------------------------------------------- | --------- | --------------------------- | ---------------------------------------------------- | --------- | ------------- | ------------------------ | -------- | ---------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| open: PendingSubmit                                   | open      | `PendingSubmit`             | n/a                                                  | nothing   | none          | empty, or no last status | `Place`  | `Working { hold: Some(Unacknowledged) }` | orders.md: Option orders acknowledged late                                                                                                      |
| open: working, not held                               | open      | `PreSubmitted`, `Submitted` | n/a                                                  | nothing   | working       | empty                    | none     | `Working { hold: None }`                 | orders.md: `open_orders` excludes finished orders                                                                                               |
| open: working, not held, change pending               | open      | `PreSubmitted`, `Submitted` | n/a                                                  | nothing   | working       | empty                    | `Modify` | `Working { hold: None }`                 | orders.md: Frames after an accepted modify                                                                                                      |
| open: PreSubmitted, trigger                           | open      | `PreSubmitted`              | n/a                                                  | nothing   | working       | `trigger`                | none     | `Working { hold: Some(Trigger) }`        | orders.md: Refused modifies leave the order working<br>orders.md: `why_held` values                                                             |
| open: PreSubmitted, trigger, change pending           | open      | `PreSubmitted`              | n/a                                                  | nothing   | working       | `trigger`                | `Modify` | `Working { hold: Some(Trigger) }`        | ASSUMED: [Statuses and listed rows of an order with an accepted modify](#statuses-and-listed-rows-of-an-order-with-an-accepted-modify)          |
| open: PendingCancel                                   | open      | `PendingCancel`             | n/a                                                  | nothing   | none, working | empty, or no last status | `Cancel` | `CancelInFlight`                         | orders.md: Weekend cancel of a PreSubmitted ES order wedges in PendingCancel<br>orders.md: Non-US orders outside and during the trading session |
| open: PendingCancel, change pending                   | open      | `PendingCancel`             | n/a                                                  | nothing   | none, working | empty, or no last status | `Modify` | `CancelInFlight`                         | ASSUMED: [Statuses and listed rows of an order with an accepted modify](#statuses-and-listed-rows-of-an-order-with-an-accepted-modify)          |
| open: Inactive (the recording may show pushed frames) | open      | `Inactive`                  | n/a                                                  | nothing   | `Inactive`    | empty                    | none     | `Inactive`                               | orders.md: Order rejected with 201: events and listings                                                                                         |
| open: Inactive, locate                                | open      | `Inactive`                  | n/a                                                  | nothing   | `Inactive`    | `locate`                 | any      | `Working { hold: Some(Locate) }`         | ASSUMED: [An Inactive short sale held for a locate](#an-inactive-short-sale-held-for-a-locate)                                                  |
| completed: Filled                                     | completed | `Filled`                    | any                                                  | something | any           | any                      | any      | `Filled`                                 | orders.md: Completed order `totalQuantity` is the unfilled quantity                                                                             |
| completed: cancelled by the trader or the system      | completed | `Cancelled`                 | `Cancelled by Trader`, starts `Cancelled by System:` | any       | any           | any                      | any      | `Cancelled { discarded: false }`         | orders.md: Completed order ids can be `0`<br>orders.md: `adjusted_order_type` and `delta_neutral_order_type` echo                               |
| completed: rejected by the system                     | completed | `Cancelled`                 | starts `Rejected by System:`                         | nothing   | any           | any                      | any      | `Rejected { created: true }`             | orders.md: Crypto orders on PAXOS: time in force and cash quantity<br>orders.md: Order rejected with 201: events and listings                   |
| completed: another row                                | completed | any                         | any                                                  | any       | any           | any                      | any      | `Finished`                               | LIBRARY: a completed row is final; no row of the table reads how this one ended                                                                 |
| open: a status ibapi does not model                   | open      | `Unknown`                   | n/a                                                  | any       | any           | any                      | any      | `Unmodeled`                              | LIBRARY: a status string this version of ibapi does not model                                                                                   |
| another open row                                      | open      | any                         | n/a                                                  | any       | any           | any                      | any      | `Unsettled`                              | LIBRARY: no recording shows this combination, so it settles nothing; read the order lists                                                       |

### Unacknowledged listings during a cut

On paper TWS on 2026-12-04, each of three cuts (short, long, and 20-minute) listed a newly placed
order as `PendingSubmit` with no fills. Each order first reported `Submitted` during recovery,
before TWS sent 1102.

The adapter keeps tracking orders listed as `ApiPending`, `PendingSubmit`, or `PendingCancel`.
An in-flight query withholds these reports while they have no fill evidence. A targeted
status-report request also withholds a zero-fill report when the cached order is still
`Submitted`. For an order with a pending cancel or modify, it withholds a held report mapped to
`Submitted`. The first working status or fill provides evidence of acknowledgement.

| Evidence                                | Acknowledgement rule                                                                                  |
| --------------------------------------- | ----------------------------------------------------------------------------------------------------- |
| Working status or fill                  | `PreSubmitted`, `Submitted`, and `Filled` acknowledge the order across frames, reports, and recovery. |
| Zero-fill held or pending-cancel status | `ApiPending`, `PendingSubmit`, and `PendingCancel` supply no acknowledgement on their own.            |
| Fills on a recovered listing            | A positive fill quantity supplies evidence independently of the listed status.                        |

`PendingSubmit` can describe a working order for interpreting a modify reply. That context
does not make the status an acknowledgement. The zero-fill `PendingCancel` rule is covered by
`test_reconnect_pending_cancel_does_not_acknowledge_held_order`.

The adapter sends its first acknowledgement even if reconciliation has already reported the order.
The execution engine applies it only before the order's first acceptance or fill. A listing that
yields no acceptance leaves the later working frame eligible to acknowledge the order. A working
`openOrder` frame deferred during a query still gets replayed after the working status arrives.

### Open items

- After an ambiguous cancel send, a completed lookup leaves a duplicate order tracked when IB
  reports fills the adapter has yet to deliver. A later live status or reconciliation can close
  the order once those fills are accounted for.
- After a node restart, a held order without a persisted route needs new venue evidence before it
  can be canceled or modified.
- Order-reference normalization strips a final colon followed by decimal digits from a nonempty
  base. If the tracker holds `O-123` and sees a separate permanent ID for an independently assigned
  `O-123:123` without another tracked identity to distinguish it, it can group both orders.
  Canceling the group can cancel both orders.

## Probes not yet run

A row that rests on an assumption carries `ASSUMED:` and links to its probe here, and a test fails
when the probe has no heading here. When a probe runs, record the wire fact in rust-ibapi, point
the rows at its heading there, and delete the probe.

### A 135 for an order id TWS does not know

- **Rows:** order frames: a 135 settles nothing about the order. The adapter logs a
  `spec gap: order frames` warning when it meets one.
- **Run on paper TWS:** none known: TWS answered every cancel of an unknown id with 10147
  ("Cancel refusals" in rust-ibapi's `docs/wire-facts/orders.md`). When the warning appears, record the
  notices around the 135.
- **When:** nothing to schedule; record it when it appears.

### Two cancels for the same raw order ID

On paper TWS, send two cancels back to back on the same raw order ID before processing either reply.
Repeat for a held order, an ID TWS never created, and a working order. Record the status frames,
notice codes, and reply order for each pair.

### A 201 for a working order with no request of the caller pending

- **Rows:** order frames: a 201 after a working status with no request pending is `Unsettled`.
  The adapter logs a `spec gap: order frames` warning when it meets one.
- **Run on paper TWS:** no run forces it. When the warning appears, record the notices and
  statuses around the 201 and what the order lists show.
- **When:** nothing to schedule; record it when it appears.

### A 201 that arrives before any status for the order

- **Rows:** order frames: a 201 with no status before it, and no request but a new order pending,
  is a rejection TWS holds a record of.
- **Run on paper TWS:** with `IBAPI_RAW_CAPTURE_DIR` set, place an order that TWS rejects with 201
  (an `ext_operator` of 17 letters, as in
  "`ext_operator` and `manual_order_indicator` on orders and cancels" in rust-ibapi's `docs/wire-facts/orders.md`)
  and record whether any OpenOrder or OrderStatus frame comes before the 201.
- **When:** a weekend is fine.
- **Observed on paper TWS, 2026-11-30, not yet in the pinned wire facts:** a 201 never came first
  in about 49 refusals of new orders: each had `Inactive` open-order and status frames before it.
  Refusals before any frame carried other codes (110, 117, 135, 321, 387, 392, 10043, 10257,
  10289, 10345). The 201 rule for a notice with no status stays, as a defensive reading.

### An Inactive short sale held for a locate

- **Rows:** an `Inactive` status or open-order listing with `why_held` set to `locate` is working.
- **Run on paper TWS:** sell short a hard-to-borrow stock and check whether an order held for a
  locate appears as `Inactive` with `why_held` set to `locate` in a status or open-order listing.
- **When:** US regular trading hours.

### A status after ApiPending for an order created at the restore of an outage

- **Rows:** order frames: a `PreSubmitted` or `Submitted` status after `ApiPending`, with nothing
  pending, is working.
- **Run on paper TWS:** place an order after the loss of TWS's link to IB, with
  `IBAPI_RAW_CAPTURE_DIR` set, and keep every status for it through the restore. Record whether an
  `ApiPending` status comes first, and which status follows it. On 2026-11-28 TWS created two such
  orders at the restore and sent `PreSubmitted`; the log shows no `ApiPending` before it
  ("Orders TWS names in 1104" in rust-ibapi's `docs/wire-facts/orders.md`).
- **When:** needs an outage; a weekend is fine.

### A 104 for a modify of an Inactive order

- **Rows:** order frames: a 104 with a modify pending after an `Inactive` status refuses the
  modify of a finished order, as after `Filled` or `Cancelled`.
- **Run on paper TWS:** place an order TWS answers with `Inactive` and a 201 (a short sale of a
  stock with `Shortable` 2, or a FOK order on a venue that refuses it), modify it, and record the
  notice and statuses. 104 is recorded for a modify of a filled or cancelled order only
  ("Refused modifies leave the order working" in rust-ibapi's `docs/wire-facts/orders.md`).
- **When:** needs a trading day.

### An Inactive status after a refused modify of a working order

- **Rows:** order frames: an `Inactive` status with a modify pending after a working status is
  `Unsettled`.
- **Run on paper TWS:** during US regular hours, modify a partly filled order and a resting order
  with an off-tick price, a size below the filled quantity, and a margin it cannot meet, and
  record every status after each refusal. Seven variants off-hours showed no `Inactive`
  ("Refused modifies leave the order working" in rust-ibapi's `docs/wire-facts/orders.md`).
- **When:** needs a trading day and a fill.

### Cancel from a new connection an order finished on an earlier one, on IB Gateway

- **Rows:** cancel replies classify 10147 as `CancelRefused(NotFound)` and 10148 with
  `state: Filled` as `CancelRefused(InState { state: Some(Filled) })`, even without a prior
  status. TWS returns 10148 with the terminal state for an order of the same client ID that
  finished shortly before, and 10147 for an unknown order or one finished longer before
  ("Cancel from a new connection of an order finished on an earlier one" in rust-ibapi's
  `docs/wire-facts/orders.md`).
- **Recorded in the pinned wire facts:** on paper IB Gateway (server 226), canceling a filled
  order from a new connection with the same client ID drew 10148 with `state: Filled`.
  [New-connection refusals]
- **Observed on paper, 2026-12-07:** on a new connection with the same client ID, IB Gateway
  (server 228) returned 10147 with no state text for a cancel of an already cancelled EUR/USD order.
  The equivalent TWS probe (server 223) returned 10148 with `state: Cancelled`.
  For a filled EUR/USD BUY, a new connection with the same client ID returned 10148 with
  `state: Filled`, as on TWS. After a Gateway restart, cancelling either filled order with
  the original client ID or the BUY with a different client ID returned 10147 with no state text.
- **Observed on paper TWS 10.54 (server 228), 2026-12-29:** the time since the order finished
  decides, not the connection: 10148 up to 8 s after `Cancelled`, either code at 10 s, and 10147
  from 15 s; after `Filled`, 10148 up to 20 s and 10147 from 48 s.
- **Run on IB Gateway:** cancel a filled order 5 s and 60 s after the fill, on the same and on a
  new connection, and from a different client ID in the same Gateway process.
- **When:** needs FX open.

### A 10318 under the order's own id with a modify pending

- **Rows:** order frames: a 10318 for a working order with a modify pending refuses that modify,
  whichever request id carries it.
- **Recorded:** a 10318 under request id 0 for a fractional modify, and under the order's own id
  for a new order only ("Refused modifies leave the order working" in rust-ibapi's
  `docs/wire-facts/orders.md`). No recording shows a 10318 under a working order's own id while a
  modify is pending.
- **Not producible on paper TWS, 28 modifies, 2026-11-30 (not yet in the pinned wire facts):** 22
  modifies of working or held orders drew 10318, 27 notices in all, every one under request id 0.
  A refusal under the order's own id came only for other causes (388 below a lot size, 104 for an
  order already cancelled). The row stays as a defensive reading.
- **Run on paper TWS:** none known. When the case appears, record every notice and its request id.

### A 388, 10243 or 10318 refusal of a new order

- **Rows:** order frames: a 388, 10243, or 10318 for a new order with no status before it is a
  refusal TWS holds no record of.
- **Recorded:** a 388 for a size below the board lot, and a 10243 or a 10318 for a fractional new
  order, each under the order's own id ("Orders TWS discards (461 and 10311)" and "Refused
  modifies leave the order working" in rust-ibapi's `docs/wire-facts/orders.md`). The frames
  around the notice are not recorded.
- **Observed on paper TWS, 2026-11-30:** a 388 for a limit order of 1 share on TSE 7203 and on
  SEHK 700 (board lot 100), a 10243 for a fractional AAPL order, and a 10318 for a fractional MES
  order. Each drew the notice and no open-order or status frame, and a cancel of the order id then
  drew 10147.
- **Run on paper TWS:** place orders that draw each code on more contracts, with
  `IBAPI_RAW_CAPTURE_DIR` set, and record whether any status frame comes before or after the notice,
  and whether a 388 or 10243 ever arrives for an order that has a status.
- **When:** a weekday is fine; a limit order far from the market rests at any time.

### A 388 on a modify of a working order

- **Rows:** order frames: a 388 for a working order with a modify pending refuses that modify and
  leaves the order working.
- **Recorded in the pinned wire facts:** on paper IB Gateway (server 226), a modify of a
  `PreSubmitted` TSE 7203 limit order to 50 shares (board lot 100) drew a 388 under the order's own
  id 86 ms later, with no echo and no status frame. The modify's request ended with it, the order
  stayed `PreSubmitted` with quantity 100 in `open_orders` 4 s later, and a modify to 200 was then
  accepted. On paper TWS (server 223) the same modify drew a 388 under the order's own id.
  [Modify refusals]
- **Recorded on paper TWS, 2026-12-01:** a modify of
  a `PreSubmitted` TSE 7203 limit order to 50 shares drew a 388 under the order's own id 4 to 9 ms
  later on TSEJ, SMART, and JPNNEXT, twice each, and nothing else for 30 s: no echo, no status, no
  `Inactive`. The order stayed `PreSubmitted` with quantity 100 and its old limit in the lists
  (`open_orders` and `all_open_orders` in the two TSEJ runs, a listing in the other four), and a
  modify to 200 was then accepted, in 6 of 6 runs. [Modify refusals]
- **Assumed:** a `Submitted` order behaves as a `PreSubmitted` one for a 388, as the row's working
  class says. An open-market probe put orders in `Submitted` (AAPL pre-market) and refused a modify
  there with a 201 instead (see the entry below), but no open venue has a board lot above 1, so a 388
  on a `Submitted` order is not recorded.
- **Run on paper TWS:** a venue with a board lot above 1 that is open, modifying a `Submitted` order
  to a size below the board lot, and record every status frame and the open-orders reply after the
  388.
- **When:** during TSE or SEHK hours.

### A 388 or 104 for a modify behind a cancel

- **Rows:** none: the table cannot see the modify. The adapter refuses it with a 104, 201, or 388 for a
  working order with a `Cancel` pending (`refuses_modify_under_cancel`).
- **Recorded on paper TWS, 2026-12-01:** with a refused
  modify (size 50 below the board lot) and a cancel sent 1 ms later, a `PreSubmitted` TSE 7203 limit
  order drew a 388 under the order's own id 4 to 5 ms later, then `Cancelled` and a 202 about
  380 ms later, in 2 of 2 runs. With the cancel sent first and the modify 0 to 1 ms later, the modify drew
  a 104 "Cannot modify a filled order." under the order's own id about 100 ms later and `Cancelled`
  about 283 ms after the cancel, in 2 of 2 runs. No echo or status frame came with either notice.
  [Modify refusals]
- **Observed on an open market, 2026-12-01 (local run):** AAPL pre-market (`Submitted`, SMART) and
  SHEL on LSE (`PreSubmitted`), 3 runs each, with gaps of 0 to 1 ms and 50 ms between the two requests.
  A refused off-tick modify drew a 201 "Invalid Price" under the order's own id, wrapped in `openOrder`
  and `orderStatus` frames that carry the old terms before and after it, and the order stayed working
  with the old terms. With the cancel after the modify (12 of 12 pairs) the 201 came first and
  `Cancelled` with a 202 followed. A `PendingCancel` status never came before the refusal in these 12
  pairs, nor in the 12 pairs of the next item; it came once, on `Submitted` AAPL, after the 201, then
  `Submitted` again, then `Cancelled` three times (that order's completed row reads "Rejected by
  System: Duplicate ID", quantity 0). With the cancel first and a valid modify after it (12 of 12
  pairs) the modify drew a 104, never an applied modify. On `PreSubmitted` SHEL the 104 came before
  `Cancelled` in 6 of 6 pairs. On `Submitted` AAPL it came before in 4 of 6 pairs and after `Cancelled`
  and the 202 in 2 of 3 pairs with no gap. The adapter closes the order at `Cancelled`, so a 104 after
  it reaches no tracked order, and the strategy's modify gets no answer: closing an order clears its
  pending modify without an event.
- **Assumed:** a 104 that precedes a real `Filled` refuses the modify too, and the `Filled` status then
  ends the cancel as before. The 388 recordings had the last status `PreSubmitted`, the open-market
  ones `Submitted` and `PreSubmitted`. A `PendingCancel` status before the notice is not recorded.
  With a `PendingCancel` status the adapter reads the order lists, and so it does for a `Submitted`
  status that follows a `PendingCancel`, which no row covers.
- **Run on paper TWS:** a venue with a board lot above 1 that is open, with the order `Submitted`.
- **When:** during TSE or SEHK hours.

### Statuses and listed rows of an order with an accepted modify

- **Rows:** order frames: a status or an open-orders row that arrives while a modify is still
  pending, after TWS accepted it: `PreSubmitted` with `trigger` after a status, `PendingCancel`,
  `Filled` or `Cancelled` after `PendingCancel`, and an open row of those states. TWS answers an
  accepted modify with no notice, so the caller's `Modify` stays pending until a status or the
  caller ends it. The working rows of a resting order are recorded ("Frames after an accepted
  modify" in rust-ibapi's `docs/wire-facts/orders.md`).
- **Run on paper TWS:** modify the price of a trigger-held trailing order, keep it, and record
  every status and the open-orders reply that follows. Then cancel one order, and fill another,
  with its modify still pending, and record the statuses.
- **When:** needs US regular hours to fill; the rest runs off-hours.

### The delay between a modify's echoed status and its refusal

- **Rows:** order frames: a 201 or 321 for a modify of a working order. Recorded refusals came
  within a few milliseconds of the echoed status, and one after `Filled`.
- **Recorded:** 16 refusals of resting orders came 0.0 to 5.7 ms after the first echo frame
  ("Refused modifies leave the order working" in rust-ibapi's `docs/wire-facts/orders.md`), so the
  wait of 1 s is far longer than any delay seen.
- **Run on paper TWS:** send modifies that TWS refuses (an off-tick price, a size below the filled
  quantity, a margin the account cannot meet) for partly filled orders, and record the time from
  each echoed status to the notice. The longest delay shows how long a caller should keep `Modify`
  pending before it stops waiting.
- **When:** needs US regular hours for the partly filled orders.

### A 355 or 10242 under request id 0 for a new order

- **Rows:** order frames: a 355 or 10242 names no order, and is read as the refusal of the one
  modify a caller has pending. If TWS sends one for another request, the rule that attributes it is
  wrong.
- **Run on paper TWS:** accept a modify of a resting order and keep it pending, then place a new
  order whose size breaks the market rule (below the minimum size increment of a stock, or a size
  that is not a multiple of the lot), and record the notice and its request id. This settles which
  request an id-0 notice belongs to.
- **When:** a weekday is fine; a limit order far from the market rests at any time.
