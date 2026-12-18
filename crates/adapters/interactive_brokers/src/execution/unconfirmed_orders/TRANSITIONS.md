# Interactive Brokers unconfirmed order transitions

The rows of `TRANSITIONS` in [`unconfirmed_orders.rs`](../unconfirmed_orders.rs) in plain words and
in table order, which follows an order from entry to exit. For each subject an event reaches,
exactly one row of that event holds. The test `test_transitions_render_as_committed` generates this
file and fails when it differs: change the table, run the test, and copy the rendering it writes
over this file.

**Terms**:

- **Link**: ibapi's link state: TWS's link to IB (up, lost since a 1100 or 2110, or unknown since
  the transport session began), the transport session, and the epoch of 1101s and 1102s. ibapi
  applies each notice to it before delivering the notice.
- **Entry**: what the machine holds for the order: none, unconfirmed (named pending creation or
  refused with 10147), or linked (of a linked list sent in part).
- **Reads start**: now while the link is up, SESSION_LINK_WAIT (30 s) after it turned unknown while
  it is unknown, and at the restore while it is lost, so an order that enters during an outage
  awaits the restore.
- **Judged**: by a read started for the order; only its row in such a read decides the order.
- **Linked, or unconfirmed with nothing accepted or filled since**: the orders whose row decides
  them; IB's reports settle the others.
- **Limit**: reads must settle the order within a span of its limit base (READ_LIMIT, 600 s). A new
  limit counts from when the reads start; the same limit keeps the base.
- **Cleanup cancel and its mark**: the cancel the adapter sends to each sent order of a linked list
  sent in part, and the mark on the tracked order that keeps TWS's answers to it from the strategy.
- **Strategy cancel**: the strategy's own cancel of the order.

**Before the machine**: when a linked order list is sent in part, `cancel_failed_linked_orders` in
`commands.rs` marks and sends a cleanup cancel for each order sent. The order stays outside the
machine unless that cancel misses its deadline or fails to send (`OrderMissedNew`) or draws 10147
(`OrderRefusedCleanupNotFoundNew`); its confirmation settles it either way (`OrderConfirmedHeld`).

In three paper TWS cuts on 2026-12-04, TWS listed new orders as PendingSubmit with no fills and
later sent Submitted before 1102. None entered the unconfirmed-order machine. See [unacknowledged
listings during a cut](../order_meaning/MEANINGS.md#unacknowledged-listings-during-a-cut).

## Entry: how an order enters

An order enters the machine when it is named pending creation (notice 1104 names it, a notice that
could have named it was lost or cannot be read, or order recovery finds it in no list), when its
cleanup cancel is not sent, or when TWS answers a cancel of it with 10147. Its reads start at once
while the link is up, at the end of the window while the link is unknown, and at the restore while
the link is lost.

| Row                               | Event                               | When                                                                                                                 | Next                                                                                                                        | Actions                      | Basis                                                                                                           |
| --------------------------------- | ----------------------------------- | -------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------- | ---------------------------- | --------------------------------------------------------------------------------------------------------------- |
| `OrderNamedNew`                   | the order is named pending creation | entry none                                                                                                           | track as unconfirmed (pending creation); reads start now, at the window's end, or at the restore if the link is lost        | none                         | fact [F1](#facts); assumed until probe [P1](#probes-not-yet-run); assumed until probe [P2](#probes-not-yet-run) |
| `OrderNamedAgain`                 | the order is named pending creation | entry unconfirmed                                                                                                    | reason pending creation; reads start again, same limit                                                                      | none                         | assumed until probe [P3](#probes-not-yet-run)                                                                   |
| `OrderNamedLinked`                | the order is named pending creation | entry linked                                                                                                         | reads start again, same limit                                                                                               | none                         | assumed until probe [P4](#probes-not-yet-run)                                                                   |
| `OrderMissedDeferred`             | its cleanup cancel was not sent     | strategy cancel pending                                                                                              | unchanged                                                                                                                   | none                         | policy [C1](#policies); assumed until probe [P5](#probes-not-yet-run); fact [F2](#facts)                        |
| `OrderMissedNew`                  | its cleanup cancel was not sent     | no strategy cancel pending; entry none or unconfirmed                                                                | track as linked; reads start now, at the window's end, or at the restore if the link is lost                                | error: handed over           | fact [F3](#facts); adapter [A1](#adapter-code); fact [F4](#facts)                                               |
| `OrderMissedAgain`                | its cleanup cancel was not sent     | no strategy cancel pending; entry linked                                                                             | reads start again, new limit                                                                                                | error: handed over           | fact [F3](#facts)                                                                                               |
| `OrderRefusedStrategyNotFoundNew` | TWS refuses a cancel of it          | strategy cancel pending; reply not found (10147); not accepted; entry none                                           | track as unconfirmed (10147); reads start now, at the window's end, or at the restore if the link is lost                   | reject the strategy's cancel | library [L1](#library); fact [F5](#facts); fact [F6](#facts)                                                    |
| `OrderRefusedCleanupNotFoundNew`  | TWS refuses a cancel of it          | no strategy cancel pending; cleanup cancel pending; reply not found (10147); not accepted; entry none or unconfirmed | track as linked, one cancel counted, not found; reads start now, at the window's end, or at the restore if the link is lost | clear the cleanup mark       | library [L1](#library); fact [F7](#facts); fact [F5](#facts)                                                    |

## Waiting: the link, ticks, and reads that fall due

TWS's link to IB, as ibapi's link state reports it, decides when reads count. A new link, transport
session, or epoch, or a new execution session, restarts every order's reads, and a tick starts a
read when one falls due, or gives an order up when its next read would fall past its limit.

| Row                              | Event                                                             | When                                                                                                                                                                  | Next                                                                  | Actions                          | Basis                                                                                                                                    |
| -------------------------------- | ----------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------- | -------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------- |
| `LinkChanged`                    | ibapi link state on notices, at connect, or before each task step | a link, session, or epoch other than the one held; link up, lost, or unknown                                                                                          | take the link, not warned; discard the read, then restart every order | info: link changed               | library [L2](#library); policy [C2](#policies)                                                                                           |
| `LinkChangedUnmodeled`           | ibapi link state on notices, at connect, or before each task step | a link, session, or epoch other than the one held; link in a state ibapi added                                                                                        | take the link, not warned; discard the read, then restart every order | log a gap                        | library [L2](#library); policy [C3](#policies)                                                                                           |
| `LinkUnchanged`                  | ibapi link state on notices, at connect, or before each task step | the link, session, and epoch held                                                                                                                                     | unchanged                                                             | none                             | library [L2](#library); adapter [A2](#adapter-code)                                                                                      |
| `LinkTickLostTooLong`            | tick, for the link                                                | link lost over 10 minutes, not warned; some order awaits the restore                                                                                                  | link warned                                                           | warn: link lost too long         | library [L2](#library); fact [F8](#facts); policy [C4](#policies)                                                                        |
| `LinkTickLostTooLongNoneWaiting` | tick, for the link                                                | link lost over 10 minutes, not warned; no order awaits the restore                                                                                                    | unchanged                                                             | none                             | library [L2](#library); policy [C5](#policies)                                                                                           |
| `LinkTickUnchanged`              | tick, for the link                                                | not lost over 10 minutes unwarned                                                                                                                                     | unchanged                                                             | none                             | library [L2](#library); adapter [A3](#adapter-code)                                                                                      |
| `OrderLinkChangeRestart`         | a link change restarts the orders                                 | link up, unknown, or in a state ibapi added                                                                                                                           | reads start again, new limit                                          | none                             | library [L2](#library); policy [C6](#policies); assumed until probe [P6](#probes-not-yet-run); fact [F9](#facts); policy [C7](#policies) |
| `OrderLinkChangeHeld`            | a link change restarts the orders                                 | link lost                                                                                                                                                             | await the restore                                                     | none                             | library [L2](#library); fact [F9](#facts)                                                                                                |
| `OrderTickGiveUp`                | tick, for the order                                               | no read in flight; reads not delayed; its next read falls over 10 minutes after its reads began (READ_LIMIT, 600 s); phase awaiting read, absent once, or cancel sent | give up                                                               | error: gave up                   | fact [F9](#facts); policy [C8](#policies)                                                                                                |
| `OrderTickGiveUpApiPending`      | tick, for the order                                               | no read in flight; reads not delayed; its next read falls over 10 minutes after its reads began (READ_LIMIT, 600 s); phase listed ApiPending                          | give up                                                               | error: gave up, still ApiPending | assumed until probe [P7](#probes-not-yet-run); policy [C8](#policies)                                                                    |
| `OrderTickReadDue`               | tick, for the order                                               | no read in flight; reads not delayed; its next read due                                                                                                               | judged by the next read                                               | none                             | fact [F10](#facts); policy [C9](#policies)                                                                                               |
| `OrderTickNotDue`                | tick, for the order                                               | no read in flight; reads not delayed; its next read not due                                                                                                           | unchanged                                                             | none                             | adapter [A4](#adapter-code)                                                                                                              |
| `OrderTickWaitsForRead`          | tick, for the order                                               | a read in flight                                                                                                                                                      | unchanged                                                             | none                             | adapter [A5](#adapter-code)                                                                                                              |
| `OrderTickWaitsForDelay`         | tick, for the order                                               | no read in flight; reads delayed                                                                                                                                      | unchanged                                                             | none                             | policy [C10](#policies)                                                                                                                  |
| `ReadsSessionStarted`            | the execution session starts                                      | always                                                                                                                                                                | discard the read, then restart every order                            | none                             | adapter [A6](#adapter-code)                                                                                                              |
| `ReadsTickInFlight`              | tick, for the reads                                               | a read in flight                                                                                                                                                      | unchanged                                                             | none                             | adapter [A5](#adapter-code)                                                                                                              |
| `ReadsTickDelayed`               | tick, for the reads                                               | no read in flight; reads delayed                                                                                                                                      | unchanged                                                             | none                             | policy [C10](#policies)                                                                                                                  |
| `ReadsTickStart`                 | tick, for the reads                                               | no read in flight; reads not delayed; some order's read due                                                                                                           | read in flight                                                        | read IB's order lists            | adapter [A7](#adapter-code)                                                                                                              |
| `ReadsTickNoneDue`               | tick, for the reads                                               | no read in flight; reads not delayed; no order's read due                                                                                                             | unchanged                                                             | none                             | adapter [A8](#adapter-code)                                                                                                              |

## Read: what a read decides

A read judges the orders it was started for. Each row it returns forgets the order, rejects it,
cancels it, or reads it again; then the read itself is done, delayed, or failed.

| Row                                                 | Event                                | When                                                                                                                                                               | Next                                                             | Actions                                                                            | Basis                                                                                                                                    |
| --------------------------------------------------- | ------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------- | ---------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------- |
| `OrderListingUnjudged`                              | its row in a read not started for it | always                                                                                                                                                             | unchanged                                                        | none                                                                               | adapter [A9](#adapter-code)                                                                                                              |
| `OrderListedSettledByReports`                       | its row in a read started for it     | unconfirmed, and Nautilus accepted or filled it since                                                                                                              | forget it                                                        | none                                                                               | assumed until probe [P8](#probes-not-yet-run); assumed until probe [P9](#probes-not-yet-run)                                             |
| `OrderListedAmbiguous`                              | its row in a read started for it     | linked, or unconfirmed with nothing accepted or filled since; entry unconfirmed; IB's lists match it only ambiguously                                              | not judged                                                       | none                                                                               | adapter [A10](#adapter-code)                                                                                                             |
| `OrderListedUnsettled`                              | its row in a read started for it     | linked, or unconfirmed with nothing accepted or filled since; entry unconfirmed; listed, its working status not shown to work                                      | reads start again, same limit                                    | none                                                                               | adapter [A11](#adapter-code)                                                                                                             |
| `OrderListedUnmodeled`                              | its row in a read started for it     | linked, or unconfirmed with nothing accepted or filled since; listed with an unmodeled status                                                                      | not judged                                                       | log a gap                                                                          | adapter [A12](#adapter-code)                                                                                                             |
| `OrderListedApiPending`                             | its row in a read started for it     | linked, or unconfirmed with nothing accepted or filled since; entry unconfirmed; listed ApiPending                                                                 | listed ApiPending, same limit                                    | none                                                                               | assumed until probe [P7](#probes-not-yet-run); policy [C11](#policies)                                                                   |
| `OrderListedRejected`                               | its row in a read started for it     | linked, or unconfirmed with nothing accepted or filled since; listed rejected                                                                                      | forget it                                                        | reject as listed                                                                   | fact [F11](#facts); adapter [A13](#adapter-code)                                                                                         |
| `OrderListedCanceled`                               | its row in a read started for it     | linked, or unconfirmed with nothing accepted or filled since; listed canceled                                                                                      | forget it                                                        | cancel, with the listed permanent ID                                               | fact [F12](#facts); fact [F6](#facts); adapter [A13](#adapter-code)                                                                      |
| `OrderListedFilledUnconfirmed`                      | its row in a read started for it     | linked, or unconfirmed with nothing accepted or filled since; entry unconfirmed; listed filled                                                                     | forget it                                                        | warn: filled; clear the cleanup mark                                               | fact [F6](#facts); adapter [A13](#adapter-code); policy [C12](#policies)                                                                 |
| `OrderListedWorkingUnconfirmed`                     | its row in a read started for it     | linked, or unconfirmed with nothing accepted or filled since; entry unconfirmed; listed working                                                                    | forget it                                                        | none                                                                               | assumed until probe [P8](#probes-not-yet-run); assumed until probe [P10](#probes-not-yet-run)                                            |
| `OrderListedAbsentOnce`                             | its row in a read started for it     | linked, or unconfirmed with nothing accepted or filled since; entry unconfirmed; listed nowhere; not absent from its last read                                     | absent once                                                      | none                                                                               | policy [C13](#policies); assumed until probe [P11](#probes-not-yet-run); assumed until probe [P12](#probes-not-yet-run)                  |
| `OrderListedAbsentTwice`                            | its row in a read started for it     | linked, or unconfirmed with nothing accepted or filled since; entry unconfirmed; listed nowhere; absent from its last read                                         | forget it                                                        | reject, with the reason of its entry                                               | fact [F1](#facts); assumed until probe [P11](#probes-not-yet-run); assumed until probe [P12](#probes-not-yet-run)                        |
| `OrderListedFilledLinked`                           | its row in a read started for it     | entry linked; listed filled                                                                                                                                        | forget it                                                        | warn: filled; clear the cleanup mark                                               | fact [F13](#facts); assumed until probe [P13](#probes-not-yet-run); adapter [A13](#adapter-code); policy [C12](#policies)                |
| `OrderListedLinkedAbsentOnce`                       | its row in a read started for it     | entry linked; a cancel of it drew 10147; listed nowhere; not absent from its last read                                                                             | absent once                                                      | none                                                                               | policy [C13](#policies); assumed until probe [P11](#probes-not-yet-run); assumed until probe [P12](#probes-not-yet-run)                  |
| `OrderListedLinkedAbsentTransmitted`                | its row in a read started for it     | entry linked; a cancel of it drew 10147; listed nowhere; absent from its last read; IB listed it working or reported on it                                         | forget it                                                        | error: reported, yet not found; clear the cleanup mark                             | assumed until probe [P14](#probes-not-yet-run); assumed until probe [P12](#probes-not-yet-run)                                           |
| `OrderListedLinkedAbsentTwice`                      | its row in a read started for it     | entry linked; a cancel of it drew 10147; listed nowhere; absent from its last read; IB never listed it working or reported on it                                   | forget it                                                        | reject as no such order                                                            | fact [F5](#facts); assumed until probe [P12](#probes-not-yet-run)                                                                        |
| `OrderListedLinkedAbsentDeferred`                   | its row in a read started for it     | entry linked; no cancel of it drew 10147; listed nowhere; strategy cancel pending                                                                                  | reads start again, same limit                                    | none                                                                               | policy [C1](#policies); assumed until probe [P5](#probes-not-yet-run); fact [F2](#facts)                                                 |
| `OrderListedLinkedAbsentExhausted`                  | its row in a read started for it     | entry linked; no cancel of it drew 10147; listed nowhere; no strategy cancel pending; 3 cancels sent; IB never listed it working or reported on it                 | forget it                                                        | error: unresolved after 3 cancels                                                  | policy [C14](#policies); fact [F2](#facts); fact [F14](#facts)                                                                           |
| `OrderListedLinkedAbsentExhaustedTransmitted`       | its row in a read started for it     | entry linked; no cancel of it drew 10147; listed nowhere; no strategy cancel pending; 3 cancels sent; IB listed it working or reported on it                       | forget it                                                        | error: unresolved after 3 cancels; clear the cleanup mark                          | policy [C14](#policies); fact [F2](#facts); fact [F14](#facts)                                                                           |
| `OrderListedLinkedAbsentCancel`                     | its row in a read started for it     | entry linked; no cancel of it drew 10147; listed nowhere; no strategy cancel pending; fewer than 3 cancels sent                                                    | cancel sent, counted                                             | warn: cancelling; mark the cleanup cancel; send a cancel, once checked just before | fact [F15](#facts)                                                                                                                       |
| `OrderListedLinkedInconclusiveDeferred`             | its row in a read started for it     | entry linked; listed ApiPending, or IB's lists match it only ambiguously; strategy cancel pending                                                                  | reads start again, same limit                                    | none                                                                               | policy [C1](#policies); assumed until probe [P5](#probes-not-yet-run); fact [F2](#facts)                                                 |
| `OrderListedLinkedInconclusiveExhausted`            | its row in a read started for it     | entry linked; listed ApiPending, or IB's lists match it only ambiguously; no strategy cancel pending; 3 cancels sent; IB never listed it working or reported on it | forget it                                                        | error: unresolved after 3 cancels                                                  | policy [C14](#policies); fact [F2](#facts); fact [F14](#facts)                                                                           |
| `OrderListedLinkedInconclusiveExhaustedTransmitted` | its row in a read started for it     | entry linked; listed ApiPending, or IB's lists match it only ambiguously; no strategy cancel pending; 3 cancels sent; IB listed it working or reported on it       | forget it                                                        | error: unresolved after 3 cancels; clear the cleanup mark                          | policy [C14](#policies); fact [F2](#facts); fact [F14](#facts)                                                                           |
| `OrderListedLinkedInconclusiveCancel`               | its row in a read started for it     | entry linked; listed ApiPending, or IB's lists match it only ambiguously; no strategy cancel pending; fewer than 3 cancels sent                                    | cancel sent, counted                                             | warn: cancelling; mark the cleanup cancel; send a cancel, once checked just before | fact [F15](#facts); assumed until probe [P15](#probes-not-yet-run); adapter [A14](#adapter-code)                                         |
| `OrderListedLinkedWorkingDeferred`                  | its row in a read started for it     | entry linked; listed working, or listed, its working status not shown to work; strategy cancel pending                                                             | transmitted; reads start again, same limit                       | none                                                                               | policy [C1](#policies); assumed until probe [P5](#probes-not-yet-run); fact [F2](#facts); assumed until probe [P10](#probes-not-yet-run) |
| `OrderListedLinkedWorkingExhausted`                 | its row in a read started for it     | entry linked; listed working, or listed, its working status not shown to work; no strategy cancel pending; 3 cancels sent                                          | forget it                                                        | error: unresolved after 3 cancels; clear the cleanup mark                          | policy [C14](#policies); fact [F2](#facts); fact [F14](#facts); assumed until probe [P10](#probes-not-yet-run)                           |
| `OrderListedLinkedWorkingCancel`                    | its row in a read started for it     | entry linked; listed working, or listed, its working status not shown to work; no strategy cancel pending; fewer than 3 cancels sent                               | transmitted; cancel sent, counted                                | warn: cancelling; mark the cleanup cancel; send a cancel, once checked just before | fact [F13](#facts); assumed until probe [P13](#probes-not-yet-run); assumed until probe [P10](#probes-not-yet-run)                       |
| `ReadsResultStale`                                  | the read's result                    | no read in flight                                                                                                                                                  | unchanged                                                        | none                                                                               | adapter [A15](#adapter-code)                                                                                                             |
| `ReadsResultAmbiguous`                              | the read's result                    | a read in flight; a row it decides is ambiguous or unmodeled                                                                                                       | reads delayed, the delay doubled                                 | none                                                                               | adapter [A16](#adapter-code); policy [C10](#policies)                                                                                    |
| `ReadsResultDone`                                   | the read's result                    | a read in flight; every row it decides is settled                                                                                                                  | read done                                                        | none                                                                               | adapter [A17](#adapter-code)                                                                                                             |
| `ReadsFailureStale`                                 | the read fails                       | no read in flight                                                                                                                                                  | unchanged                                                        | none                                                                               | adapter [A15](#adapter-code)                                                                                                             |
| `ReadsFailureFirst`                                 | the read fails                       | a read in flight; reads not failing                                                                                                                                | no order judged; reads delayed, the delay doubled; reads failing | warn: reads failing                                                                | fact [F9](#facts); policy [C10](#policies); policy [C15](#policies)                                                                      |
| `ReadsFailureAgain`                                 | the read fails                       | a read in flight; reads failing                                                                                                                                    | no order judged; reads delayed, the delay doubled                | none                                                                               | fact [F9](#facts); policy [C10](#policies)                                                                                               |

## Cancels and their answers

TWS's answers to a cancel, and a cancel the machine asked for that was not sent. The strategy's own
cancel takes its answer first; the machine keeps the answers to its cleanup cancels from the
strategy.

| Row                                     | Event                                       | When                                                                                                                                                                     | Next                                                                  | Actions                                              | Basis                                                                   |
| --------------------------------------- | ------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------- | ---------------------------------------------------- | ----------------------------------------------------------------------- |
| `OrderUnsentUntracked`                  | a cancel the machine asked for was not sent | entry none                                                                                                                                                               | unchanged                                                             | clear the cleanup mark                               | adapter [A18](#adapter-code)                                            |
| `OrderUnsentUnconfirmed`                | a cancel the machine asked for was not sent | entry unconfirmed                                                                                                                                                        | unchanged                                                             | clear the cleanup mark; log a gap                    | not reachable [U1](#not-reachable)                                      |
| `OrderUnsentResent`                     | a cancel the machine asked for was not sent | entry linked; phase cancel sent                                                                                                                                          | awaiting read, cancel uncounted                                       | clear the cleanup mark                               | policy [C16](#policies)                                                 |
| `OrderUnsentUncounted`                  | a cancel the machine asked for was not sent | entry linked; phase awaiting restore, awaiting read, absent once, listed ApiPending, or gave up                                                                          | cancel uncounted                                                      | clear the cleanup mark                               | policy [C17](#policies)                                                 |
| `OrderCancelDue`                        | its cleanup cancel is about to be sent      | no strategy cancel pending; entry linked; link up, unknown, or in a state ibapi added                                                                                    | unchanged                                                             | write the cancel now                                 | fact [F15](#facts)                                                      |
| `OrderCancelDueHeld`                    | its cleanup cancel is about to be sent      | no strategy cancel pending; entry linked; link lost                                                                                                                      | cancel uncounted; await the restore                                   | clear the cleanup mark                               | library [L2](#library); fact [F9](#facts); policy [C18](#policies)      |
| `OrderCancelDueDeferred`                | its cleanup cancel is about to be sent      | strategy cancel pending; entry linked; phase cancel sent                                                                                                                 | awaiting read, cancel uncounted                                       | clear the cleanup mark                               | policy [C1](#policies); policy [C19](#policies)                         |
| `OrderCancelDueDeferredRestarted`       | its cleanup cancel is about to be sent      | strategy cancel pending; entry linked; phase awaiting restore, awaiting read, absent once, listed ApiPending, or gave up                                                 | cancel uncounted                                                      | clear the cleanup mark                               | policy [C1](#policies); policy [C17](#policies)                         |
| `OrderCancelDueUntracked`               | its cleanup cancel is about to be sent      | entry none                                                                                                                                                               | unchanged                                                             | clear the cleanup mark                               | adapter [A19](#adapter-code)                                            |
| `OrderCancelDueUnconfirmed`             | its cleanup cancel is about to be sent      | entry unconfirmed                                                                                                                                                        | unchanged                                                             | clear the cleanup mark; log a gap                    | not reachable [U1](#not-reachable)                                      |
| `OrderRefusedStrategyNotFoundRestarted` | TWS refuses a cancel of it                  | strategy cancel pending; reply not found (10147); not accepted; entry unconfirmed; phase gave up                                                                         | reads start again, new limit                                          | reject the strategy's cancel                         | library [L1](#library); fact [F5](#facts); policy [C20](#policies)      |
| `OrderRefusedStrategyNotFoundKept`      | TWS refuses a cancel of it                  | strategy cancel pending; reply not found (10147); not accepted; entry unconfirmed; phase awaiting restore, awaiting read, absent once, cancel sent, or listed ApiPending | unchanged                                                             | reject the strategy's cancel                         | library [L1](#library); fact [F5](#facts); policy [C21](#policies)      |
| `OrderRefusedStrategyNotFoundLinked`    | TWS refuses a cancel of it                  | strategy cancel pending; reply not found (10147); not accepted; entry linked                                                                                             | not found; reads start again, same limit                              | reject the strategy's cancel                         | library [L1](#library); fact [F7](#facts)                               |
| `OrderRefusedStrategyNotFoundAccepted`  | TWS refuses a cancel of it                  | strategy cancel pending; reply not found (10147); accepted                                                                                                               | unchanged                                                             | reject the strategy's cancel; run the presence check | library [L1](#library); fact [F6](#facts); adapter [A20](#adapter-code) |
| `OrderRefusedStrategyOther`             | TWS refuses a cancel of it                  | strategy cancel pending; reply in a state (10148), inconclusive (161), or another                                                                                        | unchanged                                                             | reject the strategy's cancel; run the presence check | library [L1](#library); fact [F5](#facts); adapter [A20](#adapter-code) |
| `OrderRefusedCleanupNotFoundLinked`     | TWS refuses a cancel of it                  | no strategy cancel pending; cleanup cancel pending; reply not found (10147); not accepted; entry linked                                                                  | not found; at least one cancel counted; reads start again, same limit | clear the cleanup mark                               | library [L1](#library); fact [F7](#facts); fact [F5](#facts)            |
| `OrderRefusedCleanupNotFoundAccepted`   | TWS refuses a cancel of it                  | no strategy cancel pending; cleanup cancel pending; reply not found (10147); accepted                                                                                    | unchanged                                                             | clear the cleanup mark                               | library [L1](#library); fact [F6](#facts); policy [C22](#policies)      |
| `OrderRefusedCleanupOther`              | TWS refuses a cancel of it                  | no strategy cancel pending; cleanup cancel pending; reply in a state (10148) or inconclusive (161)                                                                       | unchanged                                                             | clear the cleanup mark                               | library [L1](#library); fact [F5](#facts)                               |
| `OrderRefusedCleanupUnexpected`         | TWS refuses a cancel of it                  | no strategy cancel pending; cleanup cancel pending; reply another                                                                                                        | unchanged                                                             | log a gap                                            | library [L1](#library); not reachable [U2](#not-reachable)              |
| `OrderRefusedUnmodeled`                 | TWS refuses a cancel of it                  | reply one ibapi added                                                                                                                                                    | unchanged                                                             | log a gap                                            | library [L1](#library); policy [C23](#policies)                         |
| `OrderRefusedUnpending`                 | TWS refuses a cancel of it                  | no strategy cancel pending; no cleanup cancel pending; reply not found (10147), in a state (10148), inconclusive (161), or another                                       | unchanged                                                             | log a gap                                            | library [L1](#library); adapter [A21](#adapter-code); fact [F5](#facts) |

## Exit: how an order leaves

An order leaves when IB reports on it, confirms a cancel of it, or closes elsewhere.

| Row                               | Event                                    | When                                                                                    | Next        | Actions                          | Basis                                                                                        |
| --------------------------------- | ---------------------------------------- | --------------------------------------------------------------------------------------- | ----------- | -------------------------------- | -------------------------------------------------------------------------------------------- |
| `OrderReportedUntracked`          | a status, open order, or execution of it | entry none                                                                              | unchanged   | none                             | adapter [A18](#adapter-code)                                                                 |
| `OrderReportedApiPending`         | a status, open order, or execution of it | entry unconfirmed or linked; reported ApiPending                                        | unchanged   | none                             | fact [F1](#facts); assumed until probe [P16](#probes-not-yet-run)                            |
| `OrderReportedUnmodeled`          | a status, open order, or execution of it | entry unconfirmed or linked; reported with an unmodeled status                          | unchanged   | log a gap                        | adapter [A12](#adapter-code)                                                                 |
| `OrderReportedCancelStatus`       | a status, open order, or execution of it | entry unconfirmed or linked; reported by a Cancelled status                             | unchanged   | log a gap                        | not reachable [U3](#not-reachable)                                                           |
| `OrderReportedUnconfirmed`        | a status, open order, or execution of it | entry unconfirmed; reported by a Cancelled open order or otherwise                      | forget it   | none                             | assumed until probe [P8](#probes-not-yet-run); assumed until probe [P9](#probes-not-yet-run) |
| `OrderReportedLinkedCanceled`     | a status, open order, or execution of it | entry linked; reported by a Cancelled open order                                        | unchanged   | none                             | fact [F15](#facts); policy [C24](#policies)                                                  |
| `OrderReportedLinkedTransmitted`  | a status, open order, or execution of it | entry linked; reported otherwise                                                        | transmitted | none                             | fact [F15](#facts); assumed until probe [P9](#probes-not-yet-run)                            |
| `OrderConfirmedLinkedHeld`        | IB confirms a cancel of it               | entry linked; IB never listed it working or reported on it; neither accepted nor filled | forget it   | reject as a held order discarded | fact [F16](#facts); fact [F17](#facts)                                                       |
| `OrderConfirmedLinkedSeen`        | IB confirms a cancel of it               | entry linked; IB never listed it working or reported on it; accepted or filled          | forget it   | accept if not yet, then cancel   | fact [F12](#facts); policy [C25](#policies)                                                  |
| `OrderConfirmedLinkedTransmitted` | IB confirms a cancel of it               | entry linked; IB listed it working or reported on it                                    | forget it   | accept if not yet, then cancel   | fact [F12](#facts); policy [C26](#policies)                                                  |
| `OrderConfirmedHeld`              | IB confirms a cancel of it               | entry none or unconfirmed; cleanup cancel pending; neither accepted nor filled          | forget it   | reject as a held order discarded | fact [F16](#facts); fact [F17](#facts); fact [F18](#facts)                                   |
| `OrderConfirmedCleanupSeen`       | IB confirms a cancel of it               | entry none or unconfirmed; cleanup cancel pending; accepted or filled                   | forget it   | accept if not yet, then cancel   | fact [F12](#facts); policy [C25](#policies)                                                  |
| `OrderConfirmedCanceled`          | IB confirms a cancel of it               | entry none or unconfirmed; no cleanup cancel pending                                    | forget it   | accept if not yet, then cancel   | fact [F12](#facts); fact [F19](#facts)                                                       |
| `OrderClosedUntracked`            | it closes elsewhere                      | entry none                                                                              | unchanged   | none                             | adapter [A18](#adapter-code)                                                                 |
| `OrderClosed`                     | it closes elsewhere                      | entry unconfirmed or linked                                                             | forget it   | none                             | adapter [A22](#adapter-code)                                                                 |

## Facts

What the wire showed, by rust-ibapi wire-fact heading or live probe.

- **F1**: orders.md: Orders TWS names in 1104: orders it named after ApiPending were never created
  and absent from every open-orders reply, 4 of 4 runs
- **F2**: orders.md: Weekend cancel of a PreSubmitted ES order wedges in PendingCancel: a cancel on
  a closed market drew no answer
- **F3**: orders.md: Held orders survive a reconnect: after a client reconnects to the same TWS
  process, only a cancel by ID reaches a held order
- **F4**: live 2026-11-29 TWS restart probe, paper TWS: a held order did not survive the restart,
  its cancel afterwards drew 10147 "OrderId ... that needs to be cancelled is not found." and IB
  listed it nowhere, while a resting order kept its order ID and permanent ID; recorded in the
  adapter guide, Orders TWS may never have created
- **F5**: orders.md: Cancel refusals: 10147 for an order never created, 10148 for a finished one,
  161 after a held order's discard; TWS 10.54 answers 10147 for a finished one too, from 15 s after
  a cancel and 48 s after a fill (adapter guide, Orders TWS may never have created)
- **F6**: orders.md: Cancel refusals: paper Gateway answers 10147 for an order finished on an
  earlier connection (a contributor report); paper TWS 10.54, server 228, answered 10147 on either
  connection from 15 s after a cancel and 48 s after a fill (2026-12-29)
- **F7**: orders.md: Linked orders, a repeated id, and order id 0: a held parent's cancel leaves its
  held child, whose own cancel draws 202 (discarded) and 161; the section's one 10147 answers a
  cancel of order id 0, which TWS never created
- **F8**: protocol.md: Internet cut: restore notices and which streams resume: four of six cuts
  ended in a 1102, a 20-minute one included, and two drew no restore notice, a 19.1 s cut with no
  1100 and a 25-minute cut
- **F9**: orders.md: Order and execution lists during an internet cut: TWS held an open-orders
  request sent after the 1100 until the farms returned, up to 1,197 s, and answered none in 1,573 s
  of a cut with no restore notice
- **F10**: orders.md: Order and execution lists during an internet cut: TWS re-sent the open orders
  2 s before the 1102
- **F11**: orders.md: Order rejected with 201: events and listings: a rejected order is listed
  Cancelled with nothing filled
- **F12**: orders.md: 202 follows its own connection's `Cancelled`: a resting order's cancel draws
  status Cancelled, then 202
- **F13**: orders.md: Linked orders, a repeated id, and order id 0: the last child sent with
  transmit true releases the whole chain, the parent going PreSubmitted then Submitted and the
  children PreSubmitted
- **F14**: live 2026-11-28 paper TWS: a EUR.USD limit's cancel stayed PendingCancel for a day;
  recorded in the adapter guide, Orders TWS may never have created
- **F15**: orders.md: `transmit` absent means held: a held order gets no status, open order, or
  execution, is listed nowhere, and only a cancel discards it
- **F16**: orders.md: `transmit` absent means held: its cancel draws status Cancelled, 202, then 161
- **F17**: live 2026-11-28 held-order probes, paper TWS: status Cancelled with the permanent ID,
  202, then 161, also through the adapter; recorded in the adapter guide, Orders TWS may never have
  created
- **F18**: orders.md: Held orders: listings, cancel sequence, other clients, release: a held order
  placed before the cut and cancelled 2 s after the 1100 drew Cancelled, 202, and 161 at once
- **F19**: orders.md: Orders TWS never acknowledges: `ApiPending` and `ApiCancelled` with perm id 0:
  the cancel of an order TWS never acknowledged drew status ApiCancelled

## Policies

Values and choices of this adapter, not facts about IB.

- **C1**: the strategy's pending cancel is left to its answer, so the machine sends none of its own
- **C2**: a new link, transport session, or epoch voids the read in flight, and every order's reads
  start again
- **C3**: ibapi's `TwsLink` is non-exhaustive: a state a later ibapi adds is distrusted as unknown,
  each order's reads counting from SESSION_LINK_WAIT (30 s) after they start, until the
  specification covers it
- **C4**: LINK_LOST_WARNING (600 s)
- **C5**: LINK_LOST_WARNING (600 s): the warning names the orders waiting on the link, so it waits
  for one
- **C6**: SESSION_LINK_WAIT (30 s)
- **C7**: READ_LIMIT (600 s): a link change starts a new limit, as reads before it no longer count
- **C8**: READ_LIMIT (600 s)
- **C9**: FIRST_READ (5 s) and SECOND_READ (30 s)
- **C10**: READ_RETRY_DELAY (1 s) and READ_RETRY_DELAY_MAX (30 s): a failed read is retried soon,
  backing off so a stalled TWS is not asked every second
- **C11**: READ_API_PENDING_DELAY_MAX (60 s) spaces the reads of an order TWS keeps ApiPending, and
  READ_LIMIT (600 s) bounds them
- **C12**: an order IB lists filled is left to its fills, which arrive through the update stream or,
  after a refused cancel, from its executions, and no answer to a cleanup cancel of it matters any
  more
- **C13**: SECOND_READ (30 s)
- **C14**: LINKED_CANCEL_ATTEMPTS (3)
- **C15**: one warning per run of failed reads; the orders' errors on giving up close it
- **C16**: LINKED_CANCEL_ATTEMPTS (3) counts cancels TWS could answer, and the read 5 s after the
  cancel decides again
- **C17**: LINKED_CANCEL_ATTEMPTS (3) counts cancels TWS could answer
- **C18**: a cleanup cancel waits for the restore, as the reads do; LINKED_CANCEL_ATTEMPTS (3)
  counts cancels TWS could answer, and the reads after the restore decide again
- **C19**: LINKED_CANCEL_ATTEMPTS (3) counts cancels TWS could answer, and the read 5 s after the
  deferred cancel decides again
- **C20**: READ_LIMIT (600 s): a fresh 10147 is new evidence, so its reads get a new limit
- **C21**: its reads run already, and an order 1104 named keeps that reason
- **C22**: an order Nautilus accepted is settled by IB's reports of it, so no read judges it
- **C23**: ibapi's `CancelReply` is non-exhaustive: a reply a later ibapi adds leaves the order, and
  any cancel pending, as they are until the specification covers it
- **C24**: an open order listing Cancelled is read as the answer to a cancel, as the status is
- **C25**: Nautilus accepted or filled the order, so it worked at IB, and its confirmation cancels
  it
- **C26**: IB reported on the order or listed it working, so it worked

## Adapter code

Adapter code a row depends on.

- **A1**: a cleanup cancel that failed to send, or that the deadline cut mid-send, may never have
  reached TWS
- **A2**: a notice that leaves ibapi's link state as it was, such as a second 1100 of one loss,
  changes nothing
- **A3**: a tick changes the link only to warn of a long loss
- **A4**: the order's read is not due
- **A5**: one read at a time
- **A6**: the session starts a new unconfirmed orders task, so a read the last task left in flight
  is discarded and every order's reads start again
- **A7**: one read judges every order due
- **A8**: no order's read is due
- **A9**: a read judges only the orders it was started for
- **A10**: `pending_creation_evidence` cannot settle the row
- **A11**: `order_meaning` reads an open row of a status the context does not read as working as
  `Unsettled`
- **A12**: ibapi's `OrderStatusKind::Unknown`
- **A13**: `parse::listed_outcome` classifies a finished row, as for the presence check
- **A14**: `pending_creation_evidence` cannot settle an ambiguous row, which cannot show the order
  gone
- **A15**: a link change discarded the read
- **A16**: `pending_creation_evidence` cannot settle a row, or `order_meaning` leaves a listed row
  unsettled
- **A17**: `pending_creation_evidence` settled every row
- **A18**: the machine holds no such order
- **A19**: the machine holds no such order: it closed, or an answer settled it, since the read asked
  for the cancel
- **A20**: the presence check resolves an order that is gone
- **A21**: the notice handler feeds every reply NotFound, InState, and Inconclusive; with no cancel
  pending one answers a cancel whose mark the machine cleared
- **A22**: `OrderTrackerState::evict_terminal` and `track_order` close it, as does
  `keep_unconfirmed_cancel` for an order TWS holds with its cancel unconfirmed

## Not reachable

Why no current caller reaches a gap row.

- **U1**: the machine sends cancels only for Linked orders
- **U2**: the notice handler feeds a cleanup cancel only the replies NotFound, InState, and
  Inconclusive
- **U3**: `accept_pending_creation_evidence` feeds such a status as `CancelConfirmed`

## Probes not yet run

Each assumed row holds until its probe runs; the module doc lists the same probes.

- **P1**: with the link up, hand over an order TWS has not acknowledged, as a lost or unreadable
  1104 or order recovery does, and watch whether absent from two reads of IB's order lists always
  means TWS never creates it
- **P2**: repeat these probes on IB Gateway
- **P3**: in an outage with two named orders, let TWS create one after the 1102 and watch whether
  1104 names the other again
- **P4**: send a linked list during an internet cut and watch whether 1104 names its held orders
- **P5**: cancel a resting order on a closed market and watch whether and when TWS answers the
  cancel
- **P6**: end an outage in 1101 rather than 1102 and watch the orders TWS named
- **P7**: place an order during an internet cut and read IB's order lists while it is ApiPending
- **P8**: place an order during an internet cut and watch for its status once TWS creates it after
  the 1102
- **P9**: let an order fill during an internet cut and watch its reports and listings after the 1102
- **P10**: short sell a stock IB holds for a locate, name the order in a 1104 or read IB's order
  lists while it is held, and watch whether IB lists it Inactive while the order works at IB
- **P11**: place an order during an internet cut and read IB's order lists 5 s and 30 s after the
  1102
- **P12**: read IB's open orders during an internet cut, read them again after the restore, and
  watch whether the held reply arrives after the reply to the later request
  (`orders_listing_held_reply` in the probe reserve)
- **P13**: release a held linked list and read IB's order lists while its orders work: are they
  listed
- **P14**: on TWS, cancel an order a minute or more after it finished and read IB's order lists
- **P15**: send a linked list during an internet cut and read IB's order lists while TWS lists its
  orders ApiPending
- **P16**: keep an order ApiPending with the link up (a broken sec-def farm or a TWS precaution
  dialog) and read IB's order lists: is it listed, and is it created later

## Library

What rust-ibapi does, by section of its state machines page, whose tables hold the evidence.

- **L1**: [state-machines.md: Cancel
  replies](https://github.com/wboayue/rust-ibapi/blob/9a615b5b11de761882fcf5c7ab695d08b6fe7d65/docs/state-machines.md#cancel-replies):
  `Notice::cancel_reply` reads 10147 as NotFound, 10148 as InState, 161 as Inconclusive, and 202 as
  Cancelled (discarded when its reason names a discard)
- **L2**: [state-machines.md: Link
  state](https://github.com/wboayue/rust-ibapi/blob/9a615b5b11de761882fcf5c7ab695d08b6fe7d65/docs/state-machines.md#link-state):
  `Client::link_state()` holds TWS's link to IB (Up, Lost since its 1100 or 2110, or Unknown since
  the transport session began), the transport session, and the epoch of 1101s and 1102s, with each
  notice applied before the notice stream delivers it
