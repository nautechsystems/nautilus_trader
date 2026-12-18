// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

//! Orders IB may never have created, and the orders of a linked list sent in part, as a state
//! machine. TWS can drop an order sent while it has lost its link to IB without a word; it names
//! such orders in notice 1104 and answers a cancel of an order it never created with 10147. A
//! 10147 alone does not show that: TWS also answers it for an order that finished some time
//! before, which IB's completed orders list. TWS also holds untransmitted, and lists nowhere, the
//! orders of a linked list sent in part. The machine reads IB's order lists once the link allows
//! it, rejects or cancels what the lists and TWS's answers show, and logs what it cannot settle. It
//! never rejects an order IB shows a fill of, and a finished listing that shows more than the
//! booked fills of an order whose cancel TWS refused ends the order through the recovery of its
//! executions.
//!
//! Interactive Brokers publishes no specification of these cases, so this module is the
//! specification: [`TRANSITIONS`] holds one row per rule with the evidence behind it, and
//! [`UnconfirmedOrders::step`] applies those rows. It takes an event and the time, returns the
//! actions to perform, reads no clock, and performs no I/O. `unconfirmed_orders/TRANSITIONS.md`
//! renders the table in plain words.
//!
//! # Stories
//!
//! Each kind of entry goes through the table in a few rows. The sequence tests named here walk
//! each story event by event and are the place to start reading.
//!
//! - **An order 1104 names** (`second_outage`, then `named_absent_twice`): `OrderNamedNew` enters
//!   it awaiting the restore while the link is lost. `LinkChanged`, on ibapi's link state up
//!   after the 1102, and `OrderLinkChangeRestart` start its reads at the restore,
//!   `OrderTickReadDue` and `ReadsTickStart` read 5 s later, `OrderListedAbsentOnce` waits for a
//!   second read 30 s after the restore, and
//!   `OrderListedAbsentTwice` rejects it. A status (`OrderReportedUnconfirmed`) or a working
//!   listing (`OrderListedWorkingUnconfirmed`) forgets it instead, and so does an Inactive listing
//!   of an order held for a short-sale locate, which [`ListedIs::of`] counts as working. A 1100
//!   between the reads (`LinkChanged`, `OrderLinkChangeHeld`) holds it until the next restore.
//! - **An order whose 1104 may be lost or unreadable**: when ibapi's notice stream lags, a notice
//!   can be lost, a 1104 among them, and a 1104 whose order IDs ibapi cannot read names no order.
//!   Each tracked order that can be one TWS never created is then handed over as if a 1104 named
//!   it: `OrderNamedNew` enters it, or `OrderNamedAgain` or `OrderNamedLinked` restart the reads
//!   of one the machine holds already, and the same rows read IB's order lists and reject it or
//!   forget it. Such an order is not accepted, has no fills, is no what-if analysis, and is not
//!   held for a short-sale locate.
//! - **An order recovery finds in no list**: after missed order updates, recovery reads IB's open
//!   and completed orders. For an order with no permanent ID, which TWS never acknowledged, that
//!   neither list shows, recovery hands the order over as if a 1104 named it, unless the machine
//!   holds it already. `OrderNamedNew` enters it and the same rows read the lists again, so one
//!   list read that precedes TWS creating the order does not reject it.
//! - **An order whose strategy cancel draws 10147** (`cancel_not_found_during_outage`,
//!   `gave_up_then_not_found`): `OrderRefusedStrategyNotFoundNew` rejects the cancel and enters the
//!   order, which then goes through the same reads.
//! - **A linked order whose cleanup cancel was not sent** (`linked_held`,
//!   `linked_stays_working`, `linked_absent_three_times`): `OrderMissedNew` enters it with an
//!   error. Once reads succeed, `OrderListedLinkedAbsentCancel` or `OrderListedLinkedWorkingCancel`
//!   cancels it, at most three times; `OrderConfirmedLinkedHeld` rejects it when TWS discards it,
//!   and `OrderListedLinkedAbsentExhausted` logs an error after three unanswered cancels. Just
//!   before each cancel goes out, `OrderCancelDue` sends it, `OrderCancelDueDeferred` leaves it
//!   to the next read when a strategy cancel went pending since
//!   (`linked_cancel_waits_for_strategy_cancel`), `OrderCancelDueHeld` to the reads after the
//!   restore when the link turned lost since (`linked_cancel_held_while_lost`), and
//!   `OrderCancelDueUntracked` drops it when the order left the machine since
//!   (`linked_cancel_dropped_once_closed`).
//! - **A linked order whose cleanup cancel drew 10147** (`linked_not_found`,
//!   `cleanup_not_found_then_listed`): `OrderRefusedCleanupNotFoundNew` enters it not found.
//!   `OrderListedLinkedAbsentOnce` and `OrderListedLinkedAbsentTwice` reject it after two reads
//!   that list it nowhere, and a read that lists it working cancels it again.
//!
//! # How a step works
//!
//! An event reaches one or more subjects: TWS's link to IB, the reads of IB's order lists, and
//! each order it concerns. For each subject the step takes the row whose [`On`] matches and whose
//! [`When`] conditions all hold, applies its [`Change`]s in order, and returns its actions
//! ([`Do`]). No two rows of one [`On`] can hold together. A subject no row matches returns
//! [`Log::SpecGap`] and stays as it was.
//!
//! - **Link events**, ibapi's link state read on a link notice, at connect, and before each tick,
//!   step the link. A row with [`Change::RestartOrders`] also discards the read in flight and
//!   steps every order, by ID, with [`On::LinkChange`].
//! - **The session's start** steps the reads, which restart every order the same way.
//! - **Order events** step the order they name.
//! - **A read's result** steps each order it lists, with [`On::ListingJudged`] if the read was
//!   started for the order and [`On::ListingUnjudged`] if not, then the reads.
//! - **A read's failure** steps the reads.
//! - **A tick** steps the link, then each order by ID, then the reads.
//!
//! # State
//!
//! The link is ibapi's link state as last read ([`Link`]): `Up`, `Lost` since its 1100 or 2110,
//! `Unknown` since the transport session began, or `Unmodeled`, a state a later ibapi adds, with
//! the session and epoch, and whether the orders waiting on a loss were logged. It is `Unknown`
//! from the machine's creation until connect steps the first snapshot. Each order holds a kind and
//! a phase:
//!
//! - **Kind**: `Unconfirmed`, named by 1104 or refused with 10147, and `Linked`, of a linked list
//!   sent in part or one whose transmitting leg IB refused, with its count of cancels sent and
//!   whether a cancel drew 10147 (`not_found`) or IB reported on it (`transmitted`).
//! - **Phase**: `AwaitingRestore` while the link is lost, `AwaitingRead` (read due 5 s after its
//!   base), `AbsentOnce` (read due 30 s after its base), `CancelSent` (read due 5 s after the
//!   cancel), `ListedApiPending` (read due as long after its base as its check has run, from 5 s
//!   to [`READ_API_PENDING_DELAY_MAX`]), and `GaveUp`.
//!
//! A read phase holds its reads: a base the next read counts from, a limit base its reads must
//! settle the order within [`READ_LIMIT`] of, and whether a read in flight judges it. The read
//! base is now while the link is up, the end of the window ([`SESSION_LINK_WAIT`] after the link
//! turned unknown) while it is unknown, and none while it is lost, which moves the order to
//! `AwaitingRestore`. A read that fails, or lists an order
//! ambiguously, delays the next by [`READ_RETRY_DELAY`], doubling up to [`READ_RETRY_DELAY_MAX`].
//! The first failed read warns and marks the reads failing, which stays until a read is done or
//! the link changes. A `GaveUp` order waits for a link change, a 1104 that names it, or a
//! strategy cancel answered with 10147, which start new reads.
//!
//! # Wire frames and events
//!
//! Callers translate each frame into one event. One classifier per frame kind decides the event:
//! [`NoticeIs::of`] for notices, on ibapi's [`Notice::cancel_reply`] for a cancel reply, and
//! [`Report::confirms_cancel`] for order statuses. A refusing reply is `NotFound` (10147),
//! `InState` (10148), or `Inconclusive` (161); a discard is `Cancelled { discarded: true }` (202).
//!
//! | Frame or call                                  | Event                                        | Stepped by                                               |
//! | ---------------------------------------------- | -------------------------------------------- | -------------------------------------------------------- |
//! | Session start                                  | `Connected`, then `Link`                     | `connect`, through `step_unconfirmed`                    |
//! | 1100, 1101, 1102, or ibapi's reconnect event   | `Link`, with `Client::link_state()`          | `handle_order_notice`, `handle_notice_event`             |
//! | 1104, for the tracked orders it names          | `NamedPending`                               | `handle_order_notice`                                    |
//! | A notice stream lag, for unaccepted orders     | `NamedPending`                               | `handle_notice_event`                                    |
//! | An unreadable 1104, for unaccepted orders      | `NamedPending`                               | `handle_order_notice`                                    |
//! | An order recovery finds in no list             | `NamedPending`                               | `hand_over_unlisted_orders`                              |
//! | A refusing or unmodeled cancel reply           | `CancelRefused`                              | `handle_cancel_refusal_notice`                           |
//! | A locate-held order's notice                   | `CancelRefused`                              | `handle_locate_order_notice`                             |
//! | orderStatus Cancelled or `ApiCancelled`          | `CancelConfirmed`                            | `handle_order_status`, `confirm_order_canceled`          |
//! | A cancel reply of a discard (202)              | `CancelConfirmed`                            | `handle_order_notice`, `confirm_order_canceled`          |
//! | Another status, an open order, or an execution | `OrderReported`                              | `accept_pending_creation_evidence`                       |
//! | An order leaves order tracking                 | `OrderClosed`                                | `evict_terminal`, `track_order`, `remove_order_tracking` |
//! | An order kept with its cancel unconfirmed      | `OrderClosed`                                | `keep_unconfirmed_cancel`                                |
//! | A cleanup cancel misses its deadline or fails  | `LinkedCleanupMissed`, with the cause        | `check_uncancelled_linked_orders`                        |
//! | A wake-up of the task                          | `Link`, then `Tick`                          | `run_unconfirmed_orders`                                 |
//! | A cleanup cancel about to be sent              | `CancelDue`                                  | `run_unconfirmed_orders`                                 |
//! | The result of a request                        | `ListsRead`, `ReadFailed`, or `CancelFailed` | `run_unconfirmed_orders`                                 |
//!
//! - **Transport**: ibapi sends no notice when the transport drops. Its link state turns
//!   `Unknown` in a new session at once, which the task reads before its next tick, and its
//!   reconnect event marks the new session live.
//! - **1104**: ibapi delivers it on the order update stream and on the global notice stream;
//!   only the global notice stream's handler steps it, so an order is named once.
//! - **Held order's discard**: TWS answers a held order's cancel with the status, then 202, then
//!   161; the status settles the order, and the 202 and 161 find it closed. A server that sends
//!   202 alone settles it the same way.
//! - **Other notices**: a notice for an order whose strategy cancel is pending goes to the modify
//!   rule first and, with no modify pending, to `CancelRefused`.
//! - **Missed cleanup cancels**: a deadline that cut the cancel mid-send counts as missed.
//! - **Cleanup cancels**: a read that asks for one marks it under its own guard; the task then
//!   steps `CancelDue` with the order's facts just before writing it, so a strategy cancel that
//!   went pending meanwhile defers it, and writes it on the `CancelNow` that step returns.
//!
//! # Facts the machine takes
//!
//! [`OrderFacts`] carries what Nautilus knows of an order: whether it accepted the order and has
//! fills for it, whether IB's last status held it for a short-sale locate, and whether a strategy
//! cancel or a cleanup cancel of it is pending. A read gives each order's row as found
//! ([`Listing`]), including the completed status text, but not why IB holds an order. Callers read
//! the facts under the guard the step runs under.
//!
//! # What the machine assumes of ibapi
//!
//! What TWS does is specified in rust-ibapi, with its evidence, on its [state machines
//! page][state-machines]; the machine reads the results and keeps only Nautilus policy.
//!
//! - **Link state** ([Link state][link-state]): `Client::link_state()` holds TWS's link to IB
//!   (`Up`, `Lost` since its 1100 or 2110, or `Unknown` since the transport session began), the
//!   transport session, and the epoch of 1101s and 1102s, with each notice applied before the
//!   notice stream delivers it. A healthy session stays `Unknown`. The machine adds only how long
//!   to distrust `Unknown` ([`SESSION_LINK_WAIT`]) and when to warn of a loss
//!   ([`LINK_LOST_WARNING`]).
//! - **Cancel replies** ([Cancel replies][cancel-replies]): `Notice::cancel_reply` says what a
//!   notice tells about a cancel, which [`NoticeIs::of`] and [`ReplyIs::of`] read instead of codes.
//! - **Order lists during a 1100** (OBSERVED, paper TWS 2026-11-30, cuts 15 s to 20 min): a
//!   completed-orders read answers at once with 0 rows, an empty answer that is false, while
//!   open-orders, executions, and contract-details reads are held until the farms return. A read
//!   that spans a loss is discarded and an order waits for the restore, so no read taken while the
//!   link is lost judges an order.
//! - **Order-list replies**: a read takes the next open-orders and completed-orders replies as the
//!   answers to its own requests. Whether TWS can send a reply it held during an outage after the
//!   reply to a request sent later is open; if it can, a read may take an older list as its own,
//!   and the two-read rule could reject an order TWS created. The rows that judge an order absent
//!   rest on that ordering until its probe (below) runs.
//!
//! [state-machines]: https://github.com/wboayue/rust-ibapi/blob/9a615b5b11de761882fcf5c7ab695d08b6fe7d65/docs/state-machines.md
//! [link-state]: https://github.com/wboayue/rust-ibapi/blob/9a615b5b11de761882fcf5c7ab695d08b6fe7d65/docs/state-machines.md#link-state
//! [cancel-replies]: https://github.com/wboayue/rust-ibapi/blob/9a615b5b11de761882fcf5c7ab695d08b6fe7d65/docs/state-machines.md#cancel-replies
//!
//! # What the machine assumes of other components
//!
//! - **Row identity**: `pending_creation_evidence` decides whether a row of IB's order lists is
//!   the order, absent, or ambiguous, from the order reference, client, permanent ID, and account.
//! - **Report identity**: `accept_pending_creation_evidence` feeds `OrderReported` only for an
//!   update whose route identifies the order, and drops an update that names an order in the
//!   machine by an ambiguous raw ID.
//! - **Listed rows**: `order_meaning` reads an open row of a working status with the status TWS
//!   sent after it, and [`ListedIs::of`] takes the class from that meaning: a row it leaves
//!   `Unsettled` is [`ListedIs::Unsettled`]. A row of a status the API does not model, or of a
//!   finished status (`Filled`, `Cancelled`, `ApiCancelled`, `Inactive`), open or completed, keeps
//!   the class [`parse::listed_outcome`] gives it, for this machine and for the presence check
//!   alike. TWS lists no finished order in an open-orders reply, so an open row of a finished
//!   status is a frame the fill or cancel pushed
//!   (`docs/wire-facts/orders.md#open_orders-excludes-finished-orders`), and settling the order
//!   once stays right. An unmodelled completed row keeps its class until a probe shows what such a
//!   row means. A completed row wins over an open row of the same order that leaves it unsettled.
//! - **Closing**: every order that leaves order tracking steps `OrderClosed`, so the machine holds
//!   only tracked orders.
//! - **Performing**: effects are performed under the guard the step ran under, including the
//!   mark of a cleanup cancel the same step asks the task to send.
//! - **Shared raw IDs, a known limit**: with a strategy cancel pending on a raw ID another route
//!   shares, a refusal meant for the other route's order rejects this strategy's cancel and clears
//!   it, as for an order with no cleanup mark; only refusals with a cleanup cancel and no strategy
//!   cancel pending are dropped on such a route
//!   (`kept_cleanup_mark_leaves_strategy_cancel_refusals_to_the_strategy` pins this). A probe that
//!   cancels two orders sharing a raw ID from two client sessions and watches which session each
//!   refusal reaches would settle it.
//! - **Held legs of a linked list, a known limit**: the machine does not know which orders belong
//!   to one list. The adapter cancels the rest of a list when a leg is rejected, but not while the
//!   machine holds the entry, so the held legs of an entry it rejects as never created stay held
//!   at TWS.
//!
//! # Evidence
//!
//! Each row names its [`Basis`]: a heading of rust-ibapi's `docs/wire-facts/orders.md` or
//! `protocol.md` or a section of its `docs/architecture.md` with what it shows, a section of its
//! `docs/state-machines.md` for what the library does, whose table holds the evidence, a live
//! probe and where it is recorded, a policy value or choice with its reason, the adapter code a
//! row depends on, an assumption with the probe that would settle it, or, for a gap row, why no
//! current caller reaches it.
//!
//! Observed here, to be recorded in rust-ibapi's wire facts; until then the adapter guide's
//! "Orders TWS may never have created" holds the record:
//!
//! - 2026-11-28, paper TWS: a held order's cancel drew status Cancelled with its permanent ID,
//!   202 "Order was discarded", then 161, through the adapter as well.
//! - 2026-11-28, paper TWS: a EUR.USD limit's cancel on a closed market stayed `PendingCancel` for
//!   a day.
//! - 2026-11-29, paper TWS: a TWS restart dropped a held order, whose cancel afterwards drew 10147
//!   "`OrderId` ... that needs to be cancelled is not found." with the order in no list, while a
//!   resting order kept its order ID and permanent ID.
//! - 2026-11-30, paper TWS: an order TWS never acknowledged, with the link up, drew no frame for 45 s
//!   and was listed in the owning client's open-orders reply as an `ApiPending` status alone, with
//!   no open row and permanent ID 0. A cancel of it drew status `ApiCancelled`, and a second cancel
//!   drew 10147.
//! - 2026-12-29, paper TWS 10.54 (server 228): the time since an order finished decides the answer
//!   to a cancel of it, not the connection. TWS drew 10148 with the state up to 8 s after
//!   `Cancelled`, either code at 10 s, and 10147 from 15 s; after `Filled`, 10148 up to 20 s and
//!   10147 from 48 s. A held order discarded by its cancel still drew 10148 after 19 s.
//!
//! Behavior not yet confirmed live, one probe per item; a test keeps this list and the assumed
//! bases equal:
//!
//! - end an outage in 1101 rather than 1102 and watch the orders TWS named
//! - in an outage with two named orders, let TWS create one after the 1102 and watch whether
//!   1104 names the other again
//! - send a linked list during an internet cut and watch whether 1104 names its held orders
//! - place an order during an internet cut and watch for its status once TWS creates it after
//!   the 1102
//! - place an order during an internet cut and read IB's order lists 5 s and 30 s after the 1102
//! - place an order during an internet cut and read IB's order lists while it is `ApiPending`
//! - send a linked list during an internet cut and read IB's order lists while TWS lists its
//!   orders `ApiPending`
//! - keep an order `ApiPending` with the link up (a broken sec-def farm or a TWS precaution
//!   dialog) and read IB's order lists: is it listed, and is it created later
//! - with the link up, hand over an order TWS has not acknowledged, as a lost or unreadable 1104
//!   or order recovery does, and watch whether absent from two reads of IB's order lists always
//!   means TWS never creates it
//! - let an order fill during an internet cut and watch its reports and listings after the 1102
//! - on TWS, cancel an order a minute or more after it finished and read IB's order lists
//! - cancel a resting order on a closed market and watch whether and when TWS answers the cancel
//! - short sell a stock IB holds for a locate, name the order in a 1104 or read IB's order lists
//!   while it is held, and watch whether IB lists it Inactive while the order works at IB
//! - read IB's open orders during an internet cut, read them again after the restore, and watch
//!   whether the held reply arrives after the reply to the later request
//!   (`orders_listing_held_reply` in the probe reserve)
//! - release a held linked list and read IB's order lists while its orders work: are they listed
//! - repeat these probes on IB Gateway
//!
//! # Building the next state machine
//!
//! This module is the pattern for the adapter's state machines. Each rule below names where this
//! module follows it.
//!
//! **The step**
//!
//! - **Pure step**: `step(event, now) -> Vec<Action>` reads no clock, sleeps, locks, or logs, and
//!   has no `unwrap`, `expect`, or `unreachable!` ([`UnconfirmedOrders::step`]). The caller
//!   passes the time and owns the timers through `next_wake`.
//! - **Rows as data**: each [`Transition`] holds the event it answers ([`On`]), its guard as
//!   conditions ([`When`]), its next state as changes ([`Change`]), its actions ([`Do`]), and its
//!   evidence ([`Basis`]). Name a row by subject, then event, then case, and order the table as
//!   the story of its subject.
//! - **Exclusive conditions**: no two rows of one [`On`] hold together, so a reader of one row
//!   needs no other and the step takes the first that holds (`apply_row`). Split a row in two,
//!   with a condition that says what each half is, rather than let one row win over another.
//! - **Facts in, actions out**: callers pass what they know as fields ([`OrderFacts`], [`Report`],
//!   [`Listing`]), and actions name exactly what to do ([`Effect::EmitRejected`], not "reject or
//!   cancel").
//! - **Gaps, not panics**: a subject no row matches, or a row that names a case as unexpected,
//!   returns [`Log::SpecGap`] with the state, the event, and the row. `log_unconfirmed` logs it at
//!   warn with [`SPEC_GAP_LOG_PREFIX`], so use in production extends the specification.
//! - **Unmodeled library values**: a variant a later ibapi adds to a `#[non_exhaustive]` enum maps
//!   to a class of its own ([`Tws::Unmodeled`], [`ReplyIs::Unmodeled`], as an unknown order status
//!   gives [`ListedIs::Unmodeled`]), whose rows report a gap. Tests cannot build such a variant, so
//!   they reach these rows through the class.
//!
//! **What lives outside the rows**: every rule is a row, except these, which each serve rows:
//!
//! - **Classifiers**: [`ListedIs::of`], [`ReportIs::of`], [`ReplyIs::of`], `listing_decides`, and
//!   [`NoticeIs::of`] turn event data into the classes a condition reads.
//! - **Changes that depend on the link**: [`Change::Enter`], [`Change::StartReads`],
//!   [`Change::StartReadsKeepingLimit`], and [`Change::ToListedApiPending`] start reads from the
//!   read base, or wait for the restore while the link is lost (`read_base`, `restarted`,
//!   `change_entry`), so the rows that start reads do not each repeat the link's three cases.
//! - **Due times and wake-ups**: `Entry::due`, `UnconfirmedOrders::due`, and
//!   [`UnconfirmedOrders::next_wake`] derive the timers from the state. A test ties them to the
//!   rows (see wake-ups below).
//! - **Fan-out**: which subjects an event reaches and in what order ("How a step works";
//!   [`UnconfirmedOrders::step`], `apply_row` for the link change). The test's `walk` restates it.
//! - **Texts**: `say` and `rejection` word an action from the case, such as the listing or the
//!   cause of a missed cleanup cancel.
//!
//! **The driver** (`run_unconfirmed_orders` in `updates.rs`)
//!
//! - **Wake-up first**: take the `Notify` future before the tick, so a notify between the tick
//!   and the sleep is not lost.
//! - **Every external step notifies**: each step outside the task calls `notify_one` after it,
//!   except the order tracker's steps of a report or a close and `confirm_order_canceled`'s step
//!   of a confirmed cancel. Their rows only forget an order or mark it transmitted, which never
//!   brings the next wake-up forward, and the exhaustive test checks that for every combination
//!   of those events.
//! - **Async apart from sync**: requests ([`Request`]) are typed apart from effects and logs. The
//!   task performs a request outside the guard and steps the machine with its result as an event
//!   ([`TaskEvent`]).
//! - **Current link under the task step's guard**: sample and apply ibapi's link state before
//!   building the task event. This lets a link change void an in-flight read or defer a cleanup
//!   cancel before the task acts on stale evidence.
//! - **Facts under the step's guard**: read the facts an event carries under the guard the step
//!   runs under, as the task does for a read's result (`step_unconfirmed_now`) and the notice
//!   handlers do for refusals and confirmations.
//!
//! **Performers**: each action kind has one performer. The task performs a [`Request`],
//! `perform_unconfirmed_effect` an [`Effect`], and `log_unconfirmed` a [`Log`]. A stepper takes
//! only events whose rows ask for what it can perform: the order tracker steps with
//! [`TrackerEvent`] (logs only), the task with [`TaskEvent`] (anything), and the notice and
//! command handlers with the other events (no requests). The exhaustive test checks every action
//! against the stepper of its event, so the error branches in `step_unconfirmed` and
//! `perform_unconfirmed_actions` cannot be reached.
//!
//! **Frames to events**: keep the mapping in one table ("Wire frames and events") and in one
//! classifier per frame kind where a pure function can express it, with a test per notice
//! (`test_notices_map_to_events`).
//!
//! **The exhaustive test** (`test_transitions_hold_for_every_state_and_event`)
//!
//! - **Values**: one value per class of each condition, and both sides of each time threshold:
//!   ticks at 0, 5, 30, 600, 620, and 650 s against read bases at 0 and 590 s with the limit base
//!   at 0, a window that ends at 30 s, and a loss at 0; ibapi's link state as each held link has
//!   it, and as a change to each kind of link. Drop a value only when every condition, change,
//!   and text reads it as one that stays:
//!   - **Facts**: nothing, accepted, or filled, with each cancel flag and with and without the
//!     locate hold. Accepted and filled together reads as accepted: the conditions on facts are
//!     `Accepted` and `AcceptedOrFilled` (and `ListingDecides`, which is not accepted or filled,
//!     and `Listed`, which reads an Inactive listing of a locate-held order as working), and no
//!     change or text reads them.
//!   - **Cancel counts**: 0, 1, and the cap of 3. A count of 2 reads as 1: below the cap, above
//!     the floor `UncountCancel` saturates at, and at least the one `CancelsAtLeastOne` sets.
//!   - **Listings**: one per [`ListedIs`] class, plus the variants whose text differs (a working
//!     row filled in part; a rejection by completed text or by Inactive).
//!     `test_listing_classes_cover_every_listing` checks the classifier over every status, part
//!     filled, and completed text, and that these listings hold every class and variant.
//!   - **Retry delay**: no condition reads it, so it rides along: 1 s with reads not failing and
//!     16 s, which doubles past the cap, with reads failing.
//! - **Product**: the full product of reads state, entry, and event for one order, one link state
//!   per test case, so the five cases run in parallel. `ROWS_NEEDING_ANOTHER_LINK` lists the link
//!   rows a case cannot apply, and a test checks that each row applies under some link.
//! - **Exclusions**: no order state is left out; an unconfirmed order in a cancel phase, which no
//!   change produces, is enumerated and the rows cover it. Reads that fail with the first retry
//!   delay are left out, as a failure doubles the delay.
//! - **Two orders**: a sample (every fifth entry with every seventh) with the link and read
//!   events, as only the conditions over all orders and the fan-out see a second order: 1,836
//!   pairs of the 63,504 that a full product would step.
//! - **Checks**: exactly one row holds for each subject (`walk`), the actions are the rows' by
//!   value (`action_holds`) and performable by the stepper, and the state equals the rows' changes
//!   replayed by `replay`. The count of combinations is exact: 1,282,976 per link state.
//! - **What is independent**: `replay` applies each change as its doc states it, `walk` restates
//!   the fan-out order, and `action_holds` states each action's value, all written apart from the
//!   machine's code. `walk` shares the rest with the machine: it matches rows with
//!   [`Transition::matches`] and builds cases with `case_with_orders`, `order_case`, and
//!   `UnconfirmedOrders::due`. A wrong condition or due time therefore passes the exhaustive test;
//!   the per-row examples, with literal states, and the sequences, with literal states and wake
//!   times, are the checks written apart from those.
//! - **Budget**: under 10 s for each case in a debug build. A new class that breaks the budget
//!   calls for a sample, stated with its reason.
//!
//! **Wake-ups**: [`UnconfirmedOrders::next_wake`] is exactly the first time a tick acts. A test
//! checks that a tick at the wake-up acts, that a tick 1 ms before does not, and that with no
//! wake-up no tick acts, over every enumerated state and after every step of the sequences.
//!
//! **Statements of intent**: the rows check themselves only against the code that runs them, so
//! intent is written apart from them. Each row has a hand-written example
//! (`test_every_row_has_an_example_that_holds`), the sequences walk the stories above, and
//! `TRANSITIONS.md`, guarded by `test_transitions_render_as_committed`, renders the table for
//! review.
//!
//! **Evidence and probes**
//!
//! - **Basis per row**: a fact names a wire-fact heading, or a live probe and where it is
//!   recorded; a policy names the constant, or the choice and its reason; an assumption names the
//!   probe that would settle it (`test_transitions_rest_on_evidence`).
//! - **Policy constants**: each timing or count is a named constant whose doc says it is policy,
//!   why it was chosen, and how the evidence bounds it.
//! - **From assumed to fact**: run the probe, record what the wire showed in rust-ibapi's wire
//!   facts (until then, in the adapter guide with the date and setup, as under "Evidence"), change
//!   the row's [`Basis::Assumed`] to a [`Basis::Fact`] that names the record, and delete the probe
//!   from the list above. `test_assumed_rows_are_listed_as_not_yet_confirmed` fails until the list
//!   and the assumed bases agree, so the list shrinks as probes run.
//!
//! **What to share**: the first shared piece is TWS's link to IB, which lives in rust-ibapi as its
//! link state, with its table and evidence there; this machine takes it as one input event and
//! cites the library's page as [`Basis::Library`]. Specify in the library what TWS does, and keep
//! in the adapter only what Nautilus decides. Between adapter machines nothing is shared yet. At
//! the second one, share first [`Basis`] with the evidence and probe-list tests, and the gap
//! logging of `log_unconfirmed`. The row type, the matcher, `walk`, and `replay` wait until the two
//! machines show that their shapes match.

use std::time::Duration;

use ahash::AHashMap;
use ibapi::{
    notices::{CancelReply, Notice},
    orders::OrderStatusKind,
};
use nautilus_model::identifiers::ClientOrderId;

use super::{
    order_meaning::OrderMeaning,
    parse::{self, ListedOutcome},
};
use crate::common::consts::{
    CONNECTIVITY_LOST_CODE, CONNECTIVITY_RESTORED_DATA_KEPT_CODE,
    CONNECTIVITY_RESTORED_DATA_LOST_CODE,
};

/// How long after ibapi's link state turns `Unknown` the machine distrusts it: reads of an order
/// marked while the link is unknown count from the end of this window.
///
/// Policy, not a fact. ibapi reports `Unknown` from the moment a transport session begins until
/// TWS sends 1100, 1101, or 1102, and a healthy session stays `Unknown`, since TWS sends nothing
/// while its link is up. TWS sent 1100 17.5 s to 131.5 s after an internet cut, so a session that
/// starts during a cut can see its window end before the 1100 arrives; how soon a new session
/// learns of a loss under way is open in rust-ibapi's `docs/block-issues.md` ("connect a client
/// during an outage and record its notices up to the restore").
pub(super) const SESSION_LINK_WAIT: Duration = Duration::from_secs(30);

/// How long after its base an order's first read is due, and its re-read after a cancel.
///
/// Policy, not a fact. TWS re-sent the open orders 2 s before its 1102 and answered held reads
/// within 0.6 s of it, so 5 s after the restore lets the restore's own updates arrive first.
pub(super) const FIRST_READ: Duration = Duration::from_secs(5);

/// How long after its base an order's second read is due.
///
/// Policy, not a fact. An option order was acknowledged 13 s after it was sent, and an order
/// 1104 named was rejected with 200 21 s after it was sent; a second read 30 s after the base
/// covers both. A downstream adapter reported acknowledgements up to 60 s late, which it does not
/// cover.
pub(super) const SECOND_READ: Duration = Duration::from_secs(30);

/// How long after its limit base reads of an order are given up.
///
/// Policy, not a fact. Reads count only while the link is up, so the limit bounds reads that keep
/// failing or timing out after the restore. During an outage TWS held an open-orders request for
/// 1,197 s, which reads that wait for the restore never meet.
pub(super) const READ_LIMIT: Duration = Duration::from_secs(600);

/// The longest delay between reads of an order TWS keeps listing `ApiPending`. Each read after
/// such a listing is due as long after it as the order's check has run, from [`FIRST_READ`] up
/// to this.
///
/// Policy, not a fact. TWS has the order but has not created it, and the reads before the limit
/// look for the change: re-read every [`FIRST_READ`], an order TWS keeps `ApiPending` would draw
/// about 120 reads of the order lists in [`READ_LIMIT`], while doubling to 60 s takes 13 and still
/// sees a creation within a minute.
pub(super) const READ_API_PENDING_DELAY_MAX: Duration = Duration::from_secs(60);

/// How long TWS can report its link to IB lost before the orders waiting on it are logged; with
/// none waiting then, the first order that starts waiting is logged.
///
/// Policy, not a fact. A 20-minute outage ended in 1102 or no restore notice, never a 1101, so
/// this only warns.
pub(super) const LINK_LOST_WARNING: Duration = Duration::from_secs(600);

/// The delay after a read that fails, doubling up to [`READ_RETRY_DELAY_MAX`]. Policy.
pub(super) const READ_RETRY_DELAY: Duration = Duration::from_secs(1);

/// The longest delay between reads that fail. Policy.
pub(super) const READ_RETRY_DELAY_MAX: Duration = Duration::from_secs(30);

/// Cancels sent to an order of a linked list sent in part before it is given up.
///
/// Policy, not a fact. TWS answered every cancel of a held or resting order within 0.2 s, and a
/// cancel of a resting order on a closed market stayed unanswered for a day, which more cancels
/// would not change.
pub(super) const LINKED_CANCEL_ATTEMPTS: u32 = 3;

/// Rejection reason of an order handed over as pending creation that two reads of IB's order
/// lists find nowhere. It names no cause of the hand-over, as each leaves the same evidence.
pub(super) const PENDING_CREATION_REJECTION: &str =
    "IB never created the order: two reads of IB's order lists found no trace of it";

/// Rejection reason of an order whose cancel TWS answered with 10147 that IB lists nowhere.
pub(super) const CANCEL_NOT_FOUND_REJECTION: &str = "IB never created the order: two reads of IB's order lists found no trace of it after TWS answered its cancel with 10147 (order not found)";

/// Rejection reason of an order of a linked list sent in part that TWS held untransmitted and
/// discarded on its cancel.
pub(super) const LINKED_HELD_DISCARDED_REJECTION: &str = "IB discarded the held order: its linked order list was sent in part, so it was never transmitted";

/// Rejection reason of an order of a linked list sent in part whose cancel TWS answered with
/// 10147 and that IB lists nowhere.
pub(super) const LINKED_NOT_FOUND_REJECTION: &str = "IB holds no such order: its linked order list was sent in part, TWS answered its cancel with 10147, and IB lists it nowhere, as when a TWS restart drops a held order";

/// The prefix of the warning that reports a subject and event no row of the specification
/// matches.
pub(super) const SPEC_GAP_LOG_PREFIX: &str =
    "IB unconfirmed orders met a case their specification does not cover";

/// TWS's link to IB as ibapi's link state reports it, with the transport session and epoch it
/// holds for: the part of [`ibapi::notices::LinkState`] the machine reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Link {
    pub(super) tws: Tws,
    pub(super) session: u64,
    pub(super) epoch: u64,
}

impl Link {
    pub(super) fn of(state: &ibapi::notices::LinkState) -> Self {
        Self {
            tws: Tws::of(state.tws),
            session: state.session,
            epoch: state.epoch,
        }
    }
}

/// TWS's link to IB as the machine reads [`ibapi::notices::TwsLink`], which is non-exhaustive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tws {
    Up,
    Lost {
        since: std::time::Instant,
    },
    Unknown {
        since: std::time::Instant,
    },
    /// A state a later ibapi adds: distrusted as `Unknown`, each order's reads counting from
    /// [`SESSION_LINK_WAIT`] after they start, and reported as a gap.
    Unmodeled,
}

impl Tws {
    fn of(tws: ibapi::notices::TwsLink) -> Self {
        match tws {
            ibapi::notices::TwsLink::Up => Self::Up,
            ibapi::notices::TwsLink::Lost { since } => Self::Lost { since },
            ibapi::notices::TwsLink::Unknown { since } => Self::Unknown { since },
            _ => Self::Unmodeled,
        }
    }
}

/// Why an order TWS may never have created, or whose cancel TWS answered with 10147, is checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UnconfirmedReason {
    /// TWS may never have created it: notice 1104 named it, a notice that could have named it was
    /// lost or unreadable, or order recovery found it in no list.
    NamedPending,
    /// TWS answered the strategy's cancel of it with 10147 (order not found).
    CancelNotFound,
}

impl UnconfirmedReason {
    fn rejection(self) -> &'static str {
        match self {
            Self::NamedPending => PENDING_CREATION_REJECTION,
            Self::CancelNotFound => CANCEL_NOT_FOUND_REJECTION,
        }
    }
}

/// Reads of an order: their base, the base of their limit, and whether a read in flight judges
/// the order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Reads {
    pub(super) base: tokio::time::Instant,
    pub(super) limit_base: tokio::time::Instant,
    pub(super) reading: bool,
}

impl Reads {
    fn new(base: tokio::time::Instant) -> Self {
        Self {
            base,
            limit_base: base,
            reading: false,
        }
    }

    fn moved_to(self, base: tokio::time::Instant) -> Self {
        Self {
            base,
            limit_base: self.limit_base,
            reading: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    AwaitingRestore,
    AwaitingRead(Reads),
    /// Absent from one read; the next is due [`SECOND_READ`] after the base.
    AbsentOnce(Reads),
    CancelSent(Reads),
    /// Listed `ApiPending` by its last read; the next is due as long after the base as the check
    /// has run, within [`FIRST_READ`] and [`READ_API_PENDING_DELAY_MAX`].
    ListedApiPending(Reads),
    GaveUp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// Rejected when two reads list it nowhere, forgotten once IB lists it or reports on it.
    Unconfirmed(UnconfirmedReason),
    /// Cancelled until IB reports it finished; TWS holds it untransmitted and lists it nowhere.
    Linked {
        cancels: u32,
        /// Whether TWS answered a cancel with 10147 (not found).
        not_found: bool,
        /// Whether IB listed it working or reported on it, so it left TWS.
        transmitted: bool,
    },
}

/// An order the machine checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Entry {
    pub(super) client_order_id: ClientOrderId,
    pub(super) kind: Kind,
    pub(super) phase: Phase,
}

impl Entry {
    pub(super) fn reads(&self) -> Option<Reads> {
        match self.phase {
            Phase::AwaitingRead(reads)
            | Phase::AbsentOnce(reads)
            | Phase::CancelSent(reads)
            | Phase::ListedApiPending(reads) => Some(reads),
            Phase::AwaitingRestore | Phase::GaveUp => None,
        }
    }

    fn reads_mut(&mut self) -> Option<&mut Reads> {
        match &mut self.phase {
            Phase::AwaitingRead(reads)
            | Phase::AbsentOnce(reads)
            | Phase::CancelSent(reads)
            | Phase::ListedApiPending(reads) => Some(reads),
            Phase::AwaitingRestore | Phase::GaveUp => None,
        }
    }

    fn due(&self) -> Option<tokio::time::Instant> {
        let reads = self.reads()?;
        let delay = match self.phase {
            Phase::AbsentOnce(_) => SECOND_READ,
            Phase::ListedApiPending(_) => reads
                .base
                .saturating_duration_since(reads.limit_base)
                .clamp(FIRST_READ, READ_API_PENDING_DELAY_MAX),
            Phase::AwaitingRead(_)
            | Phase::CancelSent(_)
            | Phase::AwaitingRestore
            | Phase::GaveUp => FIRST_READ,
        };
        Some(reads.base + delay)
    }
}

/// What Nautilus knows of an order when an event about it happens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct OrderFacts {
    /// Whether Nautilus has accepted the order.
    pub(super) accepted: bool,
    /// Whether Nautilus has applied fills to the order.
    pub(super) has_fills: bool,
    /// Whether the strategy's own cancel of the order is pending.
    pub(super) strategy_cancel_pending: bool,
    /// Whether a cleanup cancel of the order, sent for a linked list sent in part, is pending.
    pub(super) cleanup_cancel_pending: bool,
    /// Whether IB's last status held the order Inactive for a short-sale locate. A list row
    /// carries no such reason, so only the status shows it.
    pub(super) locate_held: bool,
}

/// A report of an order on the order update stream, with its status as received.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Report {
    Status(OrderStatusKind),
    OpenOrder(OrderStatusKind),
    Execution,
}

/// What a TWS notice is to the machine, by its code and, for a cancel reply, by
/// [`Notice::cancel_reply`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NoticeIs {
    /// 1100, 1101, or 1102, which ibapi applied to its link state before delivering it:
    /// [`Event::Link`] with that state.
    Link,
    /// 1104: [`Event::NamedPending`] with the tracked orders it names.
    NamedPending,
    /// A cancel reply that refuses the cancel or cannot settle it (10147, 10148, or 161):
    /// [`Event::CancelRefused`] for a tracked order, whatever is pending.
    CancelRefusal,
    /// A cancel reply of an order TWS discarded, such as a held order (202 naming a discard):
    /// [`Event::CancelConfirmed`].
    Discarded,
    /// A cancel reply a later ibapi adds: [`Event::CancelRefused`] for a tracked order, whatever
    /// is pending, which reports it as a gap and leaves the order as it is.
    CancelReplyUnmodeled,
    /// Any other code. For an order whose strategy cancel is pending and that has no modify
    /// pending, such a notice answers the cancel as [`Event::CancelRefused`].
    Other,
}

impl NoticeIs {
    pub(super) fn of(notice: &Notice) -> Self {
        match notice.code {
            CONNECTIVITY_LOST_CODE
            | CONNECTIVITY_RESTORED_DATA_LOST_CODE
            | CONNECTIVITY_RESTORED_DATA_KEPT_CODE => Self::Link,
            ibapi::notices::ORDER_CREATION_PENDING_CODE => Self::NamedPending,
            _ => match notice.cancel_reply() {
                Some(
                    CancelReply::NotFound | CancelReply::InState { .. } | CancelReply::Inconclusive,
                ) => Self::CancelRefusal,
                Some(CancelReply::Cancelled { discarded: true }) => Self::Discarded,
                // A working order's 202 reaches the strategy as other notices do
                Some(CancelReply::Cancelled { discarded: false }) | None => Self::Other,
                Some(_) => Self::CancelReplyUnmodeled,
            },
        }
    }
}

impl Report {
    /// Whether the report confirms a cancel, so it reaches the machine as `CancelConfirmed`
    /// rather than `OrderReported`.
    pub(super) fn confirms_cancel(&self) -> bool {
        matches!(
            self,
            Self::Status(OrderStatusKind::Cancelled | OrderStatusKind::ApiCancelled)
        )
    }
}

/// What a read of IB's order lists shows of an order.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Listing {
    Absent,
    /// Rows that cannot settle whether IB lists the order.
    Ambiguous,
    /// A row that identifies the order, as listed; `completed_status` is empty for an open order.
    /// `meaning` is what `order_meaning` reads of the row, and of the status that follows an open
    /// row when the row alone leaves the order unsettled.
    Listed {
        status: OrderStatusKind,
        perm_id: i64,
        filled: f64,
        completed_status: String,
        meaning: OrderMeaning,
    },
}

/// The result of a read for one order it judges.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct OrderRead {
    pub(super) order_id: i32,
    pub(super) listing: Listing,
    pub(super) facts: OrderFacts,
}

/// An order of a linked list sent in part whose cleanup cancel did not go out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CleanupMiss {
    pub(super) order_id: i32,
    pub(super) client_order_id: ClientOrderId,
    pub(super) facts: OrderFacts,
    pub(super) cause: CleanupMissCause,
}

/// Why a cleanup cancel did not go out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CleanupMissCause {
    /// The deadline passed before it was sent, or cut it mid-send.
    TimedOut,
    /// Sending it failed.
    SendFailed,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Event {
    /// The execution session started, with a new unconfirmed orders task.
    Connected,
    /// ibapi's link state, read on a link notice, at connect, and before each of the task's
    /// ticks.
    Link(Link),
    /// Notice 1104 named these tracked orders.
    NamedPending(Vec<(i32, ClientOrderId)>),
    /// TWS refused a cancel of the order with a notice: the class of its cancel reply
    /// ([`ReplyIs::of`]) and its `message`.
    CancelRefused {
        order_id: i32,
        client_order_id: ClientOrderId,
        reply: ReplyIs,
        message: String,
        facts: OrderFacts,
    },
    /// Cleanup cancels of a linked list sent in part did not go out for these orders.
    LinkedCleanupMissed(Vec<CleanupMiss>),
    /// A status, open-order record, or execution of the order arrived.
    OrderReported {
        order_id: i32,
        report: Report,
    },
    /// The order reached a terminal state elsewhere.
    OrderClosed(i32),
    /// IB confirmed a cancel of the order: a status Cancelled or `ApiCancelled`, or a 202 discard
    /// notice.
    CancelConfirmed {
        order_id: i32,
        facts: OrderFacts,
    },
    /// A cleanup cancel the machine asked for is about to be sent, with what Nautilus knows of
    /// the order then.
    CancelDue {
        order_id: i32,
        facts: OrderFacts,
    },
    /// A cancel the machine asked for was not sent.
    CancelFailed(i32),
    ListsRead(Vec<OrderRead>),
    /// A read of IB's order lists failed with this error.
    ReadFailed(String),
    Tick,
}

/// An event the order tracker steps the machine with, whose rows only change state or log.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum TrackerEvent {
    Connected,
    Link(Link),
    OrderReported { order_id: i32, report: Report },
    OrderClosed(i32),
}

impl From<TrackerEvent> for Event {
    fn from(event: TrackerEvent) -> Self {
        match event {
            TrackerEvent::Connected => Self::Connected,
            TrackerEvent::Link(link) => Self::Link(link),
            TrackerEvent::OrderReported { order_id, report } => {
                Self::OrderReported { order_id, report }
            }
            TrackerEvent::OrderClosed(order_id) => Self::OrderClosed(order_id),
        }
    }
}

/// An event the unconfirmed orders task steps the machine with: a tick, or the result of a
/// request it performed.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum TaskEvent {
    Tick,
    ListsRead(Vec<OrderRead>),
    ReadFailed(String),
    CancelDue { order_id: i32, facts: OrderFacts },
    CancelFailed(i32),
}

impl From<TaskEvent> for Event {
    fn from(event: TaskEvent) -> Self {
        match event {
            TaskEvent::Tick => Self::Tick,
            TaskEvent::ListsRead(reads) => Self::ListsRead(reads),
            TaskEvent::ReadFailed(error) => Self::ReadFailed(error),
            TaskEvent::CancelDue { order_id, facts } => Self::CancelDue { order_id, facts },
            TaskEvent::CancelFailed(order_id) => Self::CancelFailed(order_id),
        }
    }
}

/// What a step asks for, by the one place that performs it.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Action {
    /// The unconfirmed orders task performs it and steps the machine with its result.
    Request(Request),
    /// The execution session performs it under the guard the step ran under.
    Effect(Effect),
    /// `log_unconfirmed` logs it, for whoever stepped the machine.
    Log(Log),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Request {
    /// Read IB's order lists to judge these orders.
    ReadOrderLists(Vec<i32>),
    /// Send a cleanup cancel of the order once the step of [`Event::CancelDue`], taken just
    /// before, allows it.
    SendCancel(i32),
    /// Write the cleanup cancel of the order now.
    CancelNow(i32),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Effect {
    /// Look the order up at IB as after a venue notice.
    RunPresenceCheck(i32),
    EmitRejected {
        order_id: i32,
        reason: String,
    },
    /// Emit the order canceled, with the venue order ID of `perm_id`.
    EmitCanceled {
        order_id: i32,
        perm_id: i64,
    },
    /// Emit the order accepted, if Nautilus has not, then canceled.
    EmitAcceptedThenCanceled(i32),
    /// Emit the strategy's cancel of the order rejected, and clear it.
    EmitCancelRejected {
        order_id: i32,
        reason: String,
    },
    /// Mark a cleanup cancel of the order pending, so TWS's refusal of it does not reach the
    /// strategy as a cancel rejection.
    MarkCleanupCancel(i32),
    /// Clear the order's cleanup cancel mark, so no answer to it reaches the strategy.
    ClearCleanupMark(i32),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Log {
    Info(String),
    Warn(String),
    Error(String),
    /// No row matches this subject and event, or the row says so; the state is unchanged.
    SpecGap {
        state: String,
        event: String,
    },
}

/// The event as one subject meets it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum On {
    // The link
    Link,
    LinkTick,
    // The reads
    SessionStart,
    ReadsTick,
    ReadsResult,
    ReadsFailure,
    // An order
    /// A link row with [`Change::RestartOrders`] applied.
    LinkChange,
    Named,
    CleanupMissed,
    Report,
    Closed,
    CancelConfirmed,
    CancelRefused,
    CancelDue,
    CancelNotSent,
    /// The order's row in the result of a read started for it.
    ListingJudged,
    /// The order's row in the result of a read not started for it.
    ListingUnjudged,
    OrderTick,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LinkIs {
    Up,
    Lost,
    Unknown,
    /// [`Tws::Unmodeled`].
    Unmodeled,
}

/// What the machine holds for the order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EntryIs {
    None,
    Unconfirmed,
    Linked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PhaseIs {
    AwaitingRestore,
    AwaitingRead,
    AbsentOnce,
    CancelSent,
    ListedApiPending,
    GaveUp,
}

/// A report of an order, classified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReportIs {
    /// Status `ApiPending`, as a status or an open order.
    ApiPending,
    /// A status the API does not model.
    Unmodeled,
    /// An orderStatus Cancelled or `ApiCancelled`, which callers feed as `CancelConfirmed`.
    CancelStatus,
    /// An open order Cancelled or `ApiCancelled`.
    CanceledOpenOrder,
    /// Any other status or open order, or an execution.
    Other,
}

/// The cancel reply of a refusal ([`Notice::cancel_reply`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReplyIs {
    /// `NotFound` (10147): TWS knows no order by the ID, one it never created or one that
    /// finished some time before.
    NotFound,
    /// `InState` (10148): the order is in a state TWS cancels nothing in, such as one that finished
    /// shortly before.
    InState,
    /// `Inconclusive` (161): the order is not in a cancellable state.
    Inconclusive,
    /// A cancel reply a later ibapi adds.
    Unmodeled,
    /// Another notice that answers the strategy's cancel.
    Other,
}

/// A read's row for an order, classified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ListedIs {
    Absent,
    Ambiguous,
    /// A status the API does not model.
    Unmodeled,
    /// Listed `ApiPending`: TWS has the order but has not created it.
    ApiPending,
    /// The row says the order works at IB, held or not, or that a cancel is in flight; also
    /// Inactive with nothing filled for an order IB's last status held for a short-sale locate,
    /// which works at IB.
    Working,
    /// A row of a working status that `order_meaning` leaves `Unsettled` in the order's context:
    /// TWS lists the order, so it was transmitted, and the row does not say it works.
    Unsettled,
    /// A `Filled` row, completed or still listed open, for every order:
    /// [`parse::listed_outcome`] gives `Filled`.
    Filled,
    /// [`parse::listed_outcome`] gives `Rejected`, from the completed status text or an Inactive
    /// row with nothing filled.
    Rejected,
    /// A `Cancelled` or `ApiCancelled` row, completed or still listed open, for every order, or an
    /// Inactive row with a fill: [`parse::listed_outcome`] gives `Canceled`.
    Canceled,
}

impl ListedIs {
    // The class of a row. A row of a working status takes the class of the meaning `order_meaning`
    // gives it, with the status that follows an open row. A row of a status the API does not model,
    // or of a finished status (`Filled`, `Cancelled`, `ApiCancelled`, `Inactive`), keeps the class
    // `parse::listed_outcome` gives it for every order, open row or completed. TWS lists no
    // finished order in an open-orders reply, so an open row of a finished status is a pushed
    // frame. An unmodelled completed row keeps that class until a probe shows what it means.
    pub(super) fn of(listing: &Listing, facts: OrderFacts) -> Self {
        match listing {
            Listing::Absent => Self::Absent,
            Listing::Ambiguous => Self::Ambiguous,
            Listing::Listed {
                status, meaning, ..
            } => match (status, meaning) {
                (OrderStatusKind::ApiPending, _) => Self::ApiPending,
                (OrderStatusKind::Unknown(_), _) => Self::Unmodeled,
                (
                    OrderStatusKind::Filled
                    | OrderStatusKind::Cancelled
                    | OrderStatusKind::ApiCancelled
                    | OrderStatusKind::Inactive,
                    _,
                ) => Self::of_outcome(listing, facts),
                (_, OrderMeaning::Working { .. } | OrderMeaning::CancelInFlight) => Self::Working,
                (_, OrderMeaning::Unsettled) => Self::Unsettled,
                (_, _) => Self::of_outcome(listing, facts),
            },
        }
    }

    fn of_outcome(listing: &Listing, facts: OrderFacts) -> Self {
        match listed_outcome(listing) {
            Some(ListedOutcome::Rejected(reason))
                if facts.locate_held && reason == parse::INACTIVE_REJECTION =>
            {
                Self::Working
            }
            Some(ListedOutcome::Rejected(_)) => Self::Rejected,
            Some(ListedOutcome::Canceled) => Self::Canceled,
            Some(ListedOutcome::Filled) => Self::Filled,
            Some(ListedOutcome::Open) | None => Self::Working,
        }
    }
}

// The outcome `parse::listed_outcome` gives a listed row
fn listed_outcome(listing: &Listing) -> Option<ListedOutcome<'_>> {
    match listing {
        Listing::Listed {
            status,
            filled,
            completed_status,
            ..
        } => Some(parse::listed_outcome(
            status,
            *filled,
            parse::completed_rejection_text(completed_status),
        )),
        Listing::Absent | Listing::Ambiguous => None,
    }
}

// Whether a read's row decides the order: it is Linked, or Unconfirmed with nothing accepted or
// filled since it was marked
fn listing_decides(entry: Option<&Entry>, facts: OrderFacts) -> bool {
    match entry.map(|entry| entry.kind) {
        Some(Kind::Linked { .. }) => true,
        Some(Kind::Unconfirmed(_)) => !facts.accepted && !facts.has_fills,
        None => false,
    }
}

// Whether a read's row leaves the order it judges for a later read: an unmodeled status the row
// decides, or an ambiguous match of an unconfirmed order, as a linked order is cancelled anyway
fn leaves_unsettled(entry: Option<&Entry>, read: &OrderRead) -> bool {
    listing_decides(entry, read.facts)
        && match ListedIs::of(&read.listing, read.facts) {
            ListedIs::Unmodeled => true,
            ListedIs::Ambiguous | ListedIs::Unsettled => {
                entry.is_some_and(|entry| matches!(entry.kind, Kind::Unconfirmed(_)))
            }
            ListedIs::Absent
            | ListedIs::ApiPending
            | ListedIs::Working
            | ListedIs::Filled
            | ListedIs::Rejected
            | ListedIs::Canceled => false,
        }
}

/// When the order's next read falls due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DueIs {
    NotDue,
    WithinLimit,
    PastLimit,
}

/// A condition of a row. A list condition holds when the value is one of those listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum When {
    /// The link the event brings, for a link event, or the link the machine holds.
    Link(&'static [LinkIs]),
    /// ibapi's link state differs from the one the machine holds.
    LinkChanged(bool),
    /// The link has been lost for [`LINK_LOST_WARNING`] with no warning yet.
    LostTooLong(bool),
    /// Some order waits for the restore.
    OrdersAwaitRestore(bool),
    ReadInFlight(bool),
    /// A delay after a failed or ambiguous read is running.
    ReadsDelayed(bool),
    /// A read failed with no read done or link change since.
    ReadsFailing(bool),
    /// Some order's read is due within its limit.
    OrdersDue(bool),
    /// The read's result leaves an order it judges for a later read: an unmodeled status, or an
    /// ambiguous match of an unconfirmed order.
    AmbiguousRows(bool),
    Entry(&'static [EntryIs]),
    Phase(&'static [PhaseIs]),
    /// The order's last read listed it nowhere: it is `AbsentOnce`.
    AbsentLastRead(bool),
    /// The read's row decides the order: it is Linked, or Unconfirmed with nothing accepted or
    /// filled since it was marked.
    ListingDecides(bool),
    /// The order is Linked and a cancel of it drew 10147 (`true`) or not (`false`).
    LinkedNotFound(bool),
    /// The order is Linked and IB listed it working or reported on it (`true`) or not.
    LinkedTransmitted(bool),
    /// The order is Linked and [`LINKED_CANCEL_ATTEMPTS`] cancels were sent (`true`) or fewer.
    LinkedCancelsAtCap(bool),
    Accepted(bool),
    /// Nautilus has accepted the order or applied fills to it.
    AcceptedOrFilled(bool),
    StrategyCancel(bool),
    CleanupCancel(bool),
    Reported(&'static [ReportIs]),
    Reply(&'static [ReplyIs]),
    Listed(&'static [ListedIs]),
    Due(&'static [DueIs]),
}

/// A change a row makes to its subject, applied in the row's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Change {
    /// The link of the event, not warned.
    TakeLink,
    LinkWarned,
    /// Discards the read in flight, its delay, and its failures, then steps every order with
    /// [`On::LinkChange`].
    RestartOrders,
    ReadStarted,
    /// The read is done, its delay cleared, and the reads no longer failing.
    ReadDone,
    /// The read is done and the next is delayed by the retry delay, which doubles.
    ReadsDelayed,
    /// No order is judged by a read in flight any more.
    ReadsCleared,
    /// The reads are failing, until a read is done or the link changes.
    ReadsFailing,
    Forget,
    /// A new entry of this kind whose reads start from the read base with a new limit.
    Enter(NewEntry),
    /// `AwaitingRead` from the read base with a new limit; `AwaitingRestore` while the link is
    /// lost.
    StartReads,
    /// `AwaitingRead` from the read base, keeping the limit of reads that run, or with a new one
    /// when none run; `AwaitingRestore` while the link is lost.
    StartReadsKeepingLimit,
    /// `AwaitingRestore`, as the link is lost.
    ToAwaitingRestore,
    /// `AbsentOnce`, same reads.
    ToAbsentOnce,
    /// `ListedApiPending` from the read base, keeping the limit; `AwaitingRestore` while the link
    /// is lost.
    ToListedApiPending,
    ToGaveUp,
    /// `CancelSent` from now, keeping the limit; one more cancel counted.
    CountCancelSent,
    /// `CancelSent` back to `AwaitingRead` with the same reads; one cancel fewer counted.
    UncountUnsentCancel,
    /// One cancel fewer counted.
    UncountCancel,
    /// A read in flight judges the order.
    MarkReading,
    /// The read in flight no longer judges the order.
    UnmarkReading,
    SetReason(UnconfirmedReason),
    MarkNotFound,
    MarkTransmitted,
    /// At least one cancel counted.
    CancelsAtLeastOne,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NewEntry {
    Unconfirmed(UnconfirmedReason),
    Linked,
    /// Linked, one cancel counted, not found.
    LinkedNotFound,
}

/// An action of a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Do {
    /// Read the orders whose read is due.
    ReadOrderLists,
    SendCancel,
    /// Write the cleanup cancel the step's event is about.
    CancelNow,
    RunPresenceCheck,
    Reject(Why),
    /// Emit canceled, with the listed permanent ID.
    EmitCanceled,
    EmitAcceptedThenCanceled,
    /// Reject the strategy's cancel with the notice text.
    EmitCancelRejected,
    /// Mark the cleanup cancel the row sends, under the guard of the same step.
    MarkCleanupCancel,
    ClearCleanupMark,
    Info(Say),
    Warn(Say),
    Error(Say),
    SpecGap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Why {
    /// 1104 or 10147, as the entry's reason says.
    EntryReason,
    HeldDiscarded,
    LinkedNotFound,
    /// The reason [`parse::listed_outcome`] gives the row, else `INACTIVE_REJECTION`.
    Listed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Say {
    LinkChanged,
    LinkLostTooLong,
    ReadsFailing,
    Cancelling,
    FilledUnconfirmed,
    FilledLinked,
    HandedOver,
    GaveUp,
    GaveUpApiPending,
    Exhausted,
    ReportedNotFound,
}

/// What a row rests on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Basis {
    /// A wire-fact heading with what it shows, or a live probe and where it is recorded.
    Fact(&'static str),
    /// A section of rust-ibapi's `docs/state-machines.md` with what the library does there.
    Library(&'static str),
    /// A value or choice of this adapter, not a fact about IB: the constant, or the choice and
    /// its reason.
    Policy(&'static str),
    /// Adapter code the row depends on.
    Adapter(&'static str),
    /// Not yet confirmed live; the probe that would settle it.
    Assumed(&'static str),
    /// A gap row no current caller reaches, with the reason.
    NotReachable(&'static str),
}

/// A row of the specification: on `on`, when every condition holds, the subject takes `next`
/// and returns `actions`.
#[derive(Clone, Copy, Debug)]
pub(super) struct Transition {
    pub(super) name: &'static str,
    pub(super) on: On,
    pub(super) when: &'static [When],
    pub(super) next: &'static [Change],
    pub(super) actions: &'static [Do],
    pub(super) evidence: &'static [Basis],
}

const fn row(
    name: &'static str,
    on: On,
    when: &'static [When],
    next: &'static [Change],
    actions: &'static [Do],
    evidence: &'static [Basis],
) -> Transition {
    Transition {
        name,
        on,
        when,
        next,
        actions,
        evidence,
    }
}

const P_1101: &str = "end an outage in 1101 rather than 1102 and watch the orders TWS named";
const P_RENAMED: &str = "in an outage with two named orders, let TWS create one after the 1102 and watch whether 1104 names the other again";
const P_LINKED_NAMED: &str =
    "send a linked list during an internet cut and watch whether 1104 names its held orders";
const P_CREATED_LATER: &str = "place an order during an internet cut and watch for its status once TWS creates it after the 1102";
const P_TWO_READS: &str =
    "place an order during an internet cut and read IB's order lists 5 s and 30 s after the 1102";
const P_LISTED_API_PENDING: &str =
    "place an order during an internet cut and read IB's order lists while it is ApiPending";
const P_LINKED_API_PENDING: &str = "send a linked list during an internet cut and read IB's order lists while TWS lists its orders ApiPending";
const P_API_PENDING_LINK_UP: &str = "keep an order ApiPending with the link up (a broken sec-def farm or a TWS precaution dialog) and read IB's order lists: is it listed, and is it created later";
const P_HANDED_OVER_LINK_UP: &str = "with the link up, hand over an order TWS has not acknowledged, as a lost or unreadable 1104 or order recovery does, and watch whether absent from two reads of IB's order lists always means TWS never creates it";
const P_FILL_OUTAGE: &str =
    "let an order fill during an internet cut and watch its reports and listings after the 1102";
const P_TRANSMITTED_NOT_FOUND: &str =
    "on TWS, cancel an order a minute or more after it finished and read IB's order lists";
const P_STRATEGY_ANSWERED: &str =
    "cancel a resting order on a closed market and watch whether and when TWS answers the cancel";
const P_LOCATE_HELD: &str = "short sell a stock IB holds for a locate, name the order in a 1104 or read IB's order lists while it is held, and watch whether IB lists it Inactive while the order works at IB";
const P_GATEWAY: &str = "repeat these probes on IB Gateway";
const P_RELEASED_LISTED: &str =
    "release a held linked list and read IB's order lists while its orders work: are they listed";
const P_HELD_REPLY_ORDER: &str = "read IB's open orders during an internet cut, read them again after the restore, and watch whether the held reply arrives after the reply to the later request (`orders_listing_held_reply` in the probe reserve)";

const OUTAGE_RESTORE: Basis = Basis::Fact(
    "protocol.md: Internet cut: restore notices and which streams resume: four of six cuts ended in a 1102, a 20-minute one included, and two drew no restore notice, a 19.1 s cut with no 1100 and a 25-minute cut",
);
const OUTAGE_HELD: Basis = Basis::Fact(
    "orders.md: Order and execution lists during an internet cut: TWS held an open-orders request sent after the 1100 until the farms returned, up to 1,197 s, and answered none in 1,573 s of a cut with no restore notice",
);
const NAMED: Basis = Basis::Fact(
    "orders.md: Orders TWS names in 1104: orders it named after ApiPending were never created and absent from every open-orders reply, 4 of 4 runs",
);
const HELD: Basis = Basis::Fact(
    "orders.md: `transmit` absent means held: a held order gets no status, open order, or execution, is listed nowhere, and only a cancel discards it",
);
const HELD_DISCARD: Basis = Basis::Fact(
    "orders.md: `transmit` absent means held: its cancel draws status Cancelled, 202, then 161",
);
const HELD_DISCARD_OUTAGE: Basis = Basis::Fact(
    "orders.md: Held orders: listings, cancel sequence, other clients, release: a held order placed before the cut and cancelled 2 s after the 1100 drew Cancelled, 202, and 161 at once",
);
const HELD_PROBE: Basis = Basis::Fact(
    "live 2026-11-28 held-order probes, paper TWS: status Cancelled with the permanent ID, 202, then 161, also through the adapter; recorded in the adapter guide, Orders TWS may never have created",
);
const HELD_CHILDREN: Basis = Basis::Fact(
    "orders.md: Linked orders, a repeated id, and order id 0: a held parent's cancel leaves its held child, whose own cancel draws 202 (discarded) and 161; the section's one 10147 answers a cancel of order id 0, which TWS never created",
);
const HELD_RECONNECT: Basis = Basis::Fact(
    "orders.md: Held orders survive a reconnect: after a client reconnects to the same TWS process, only a cancel by ID reaches a held order",
);
const HELD_RESTART: Basis = Basis::Fact(
    "live 2026-11-29 TWS restart probe, paper TWS: a held order did not survive the restart, its cancel afterwards drew 10147 \"OrderId ... that needs to be cancelled is not found.\" and IB listed it nowhere, while a resting order kept its order ID and permanent ID; recorded in the adapter guide, Orders TWS may never have created",
);
const REFUSALS: Basis = Basis::Fact(
    "orders.md: Cancel refusals: 10147 for an order never created, 10148 for a finished one, 161 after a held order's discard; TWS 10.54 answers 10147 for a finished one too, from 15 s after a cancel and 48 s after a fill (adapter guide, Orders TWS may never have created)",
);
const GATEWAY_FINISHED: Basis = Basis::Fact(
    "orders.md: Cancel refusals: paper Gateway answers 10147 for an order finished on an earlier connection (a contributor report); paper TWS 10.54, server 228, answered 10147 on either connection from 15 s after a cancel and 48 s after a fill (2026-12-29)",
);
const REPLIES: Basis = Basis::Fact(
    "orders.md: 202 follows its own connection's `Cancelled`: a resting order's cancel draws status Cancelled, then 202",
);
const LISTED_REJECTED: Basis = Basis::Fact(
    "orders.md: Order rejected with 201: events and listings: a rejected order is listed Cancelled with nothing filled",
);
const WEDGE: Basis = Basis::Fact(
    "orders.md: Weekend cancel of a PreSubmitted ES order wedges in PendingCancel: a cancel on a closed market drew no answer",
);
const WEDGE_PROBE: Basis = Basis::Fact(
    "live 2026-11-28 paper TWS: a EUR.USD limit's cancel stayed PendingCancel for a day; recorded in the adapter guide, Orders TWS may never have created",
);
const RELEASED: Basis = Basis::Fact(
    "orders.md: Linked orders, a repeated id, and order id 0: the last child sent with transmit true releases the whole chain, the parent going PreSubmitted then Submitted and the children PreSubmitted",
);
const WINDOW: Basis = Basis::Policy("SESSION_LINK_WAIT");
const CANCEL_REPLIES: Basis = Basis::Library(
    "state-machines.md: Cancel replies: `Notice::cancel_reply` reads 10147 as NotFound, 10148 as InState, 161 as Inconclusive, and 202 as Cancelled (discarded when its reason names a discard)",
);
const LINK_STATE: Basis = Basis::Library(
    "state-machines.md: Link state: `Client::link_state()` holds TWS's link to IB (Up, Lost since its 1100 or 2110, or Unknown since the transport session began), the transport session, and the epoch of 1101s and 1102s, with each notice applied before the notice stream delivers it",
);
const RETRY: Basis = Basis::Policy(
    "READ_RETRY_DELAY and READ_RETRY_DELAY_MAX: a failed read is retried soon, backing off so a stalled TWS is not asked every second",
);
const SHARED: Basis =
    Basis::Adapter("`parse::listed_outcome` classifies a finished row, as for the presence check");
const FILLED: Basis = Basis::Policy(
    "an order IB lists filled is left to its fills, which arrive through the update stream or, after a refused cancel, from its executions, and no answer to a cleanup cancel of it matters any more",
);
const WORKED: Basis = Basis::Policy(
    "Nautilus accepted or filled the order, so it worked at IB, and its confirmation cancels it",
);
const DEFERRED: Basis = Basis::Policy(
    "the strategy's pending cancel is left to its answer, so the machine sends none of its own",
);

use Change as C;
use Do as D;
use When as W;

/// The specification, in the order an order meets it: how it enters, how it waits for the link
/// and its reads, how a read judges it, the cancels and their answers, and how it leaves. The conditions of the rows of one
/// [`On`] never hold together, so exactly one row applies to each subject.
pub(super) const TRANSITIONS: &[Transition] = &[
    // Entry: an order notice 1104 names
    row(
        "OrderNamedNew",
        On::Named,
        &[W::Entry(&[EntryIs::None])],
        &[C::Enter(NewEntry::Unconfirmed(
            UnconfirmedReason::NamedPending,
        ))],
        &[],
        &[
            NAMED,
            Basis::Assumed(P_HANDED_OVER_LINK_UP),
            Basis::Assumed(P_GATEWAY),
        ],
    ),
    row(
        "OrderNamedAgain",
        On::Named,
        &[W::Entry(&[EntryIs::Unconfirmed])],
        &[
            C::SetReason(UnconfirmedReason::NamedPending),
            C::StartReadsKeepingLimit,
        ],
        &[],
        &[Basis::Assumed(P_RENAMED)],
    ),
    row(
        "OrderNamedLinked",
        On::Named,
        &[W::Entry(&[EntryIs::Linked])],
        &[C::StartReadsKeepingLimit],
        &[],
        &[Basis::Assumed(P_LINKED_NAMED)],
    ),
    // Entry: an order of a linked list sent in part whose cleanup cancel missed its deadline or
    // failed to send
    row(
        "OrderMissedDeferred",
        On::CleanupMissed,
        &[W::StrategyCancel(true)],
        &[],
        &[],
        &[DEFERRED, Basis::Assumed(P_STRATEGY_ANSWERED), WEDGE],
    ),
    row(
        "OrderMissedNew",
        On::CleanupMissed,
        &[
            W::StrategyCancel(false),
            W::Entry(&[EntryIs::None, EntryIs::Unconfirmed]),
        ],
        &[C::Enter(NewEntry::Linked)],
        &[D::Error(Say::HandedOver)],
        &[
            HELD_RECONNECT,
            Basis::Adapter(
                "a cleanup cancel that failed to send, or that the deadline cut mid-send, may never have reached TWS",
            ),
            HELD_RESTART,
        ],
    ),
    row(
        "OrderMissedAgain",
        On::CleanupMissed,
        &[W::StrategyCancel(false), W::Entry(&[EntryIs::Linked])],
        &[C::StartReads],
        &[D::Error(Say::HandedOver)],
        &[HELD_RECONNECT],
    ),
    // Entry: a strategy cancel or a cleanup cancel answered with 10147 for an order the machine
    // does not hold
    row(
        "OrderRefusedStrategyNotFoundNew",
        On::CancelRefused,
        &[
            W::StrategyCancel(true),
            W::Reply(&[ReplyIs::NotFound]),
            W::Accepted(false),
            W::Entry(&[EntryIs::None]),
        ],
        &[C::Enter(NewEntry::Unconfirmed(
            UnconfirmedReason::CancelNotFound,
        ))],
        &[D::EmitCancelRejected],
        &[CANCEL_REPLIES, REFUSALS, GATEWAY_FINISHED],
    ),
    row(
        "OrderRefusedCleanupNotFoundNew",
        On::CancelRefused,
        &[
            W::StrategyCancel(false),
            W::CleanupCancel(true),
            W::Reply(&[ReplyIs::NotFound]),
            W::Accepted(false),
            W::Entry(&[EntryIs::None, EntryIs::Unconfirmed]),
        ],
        &[C::Enter(NewEntry::LinkedNotFound)],
        &[D::ClearCleanupMark],
        &[CANCEL_REPLIES, HELD_CHILDREN, REFUSALS],
    ),
    // Waiting: TWS's link to IB, as ibapi's link state reports it
    row(
        "LinkChanged",
        On::Link,
        &[
            W::LinkChanged(true),
            W::Link(&[LinkIs::Up, LinkIs::Lost, LinkIs::Unknown]),
        ],
        &[C::TakeLink, C::RestartOrders],
        &[D::Info(Say::LinkChanged)],
        &[
            LINK_STATE,
            Basis::Policy(
                "a new link, transport session, or epoch voids the read in flight, and every order's reads start again",
            ),
        ],
    ),
    row(
        "LinkChangedUnmodeled",
        On::Link,
        &[W::LinkChanged(true), W::Link(&[LinkIs::Unmodeled])],
        &[C::TakeLink, C::RestartOrders],
        &[D::SpecGap],
        &[
            LINK_STATE,
            Basis::Policy(
                "ibapi's `TwsLink` is non-exhaustive: a state a later ibapi adds is distrusted as unknown, each order's reads counting from SESSION_LINK_WAIT after they start, until the specification covers it",
            ),
        ],
    ),
    row(
        "LinkUnchanged",
        On::Link,
        &[W::LinkChanged(false)],
        &[],
        &[],
        &[
            LINK_STATE,
            Basis::Adapter(
                "a notice that leaves ibapi's link state as it was, such as a second 1100 of one loss, changes nothing",
            ),
        ],
    ),
    row(
        "LinkTickLostTooLong",
        On::LinkTick,
        &[W::LostTooLong(true), W::OrdersAwaitRestore(true)],
        &[C::LinkWarned],
        &[D::Warn(Say::LinkLostTooLong)],
        &[
            LINK_STATE,
            OUTAGE_RESTORE,
            Basis::Policy("LINK_LOST_WARNING"),
        ],
    ),
    // The warning waits for the first order that starts waiting on the link
    row(
        "LinkTickLostTooLongNoneWaiting",
        On::LinkTick,
        &[W::LostTooLong(true), W::OrdersAwaitRestore(false)],
        &[],
        &[],
        &[
            LINK_STATE,
            Basis::Policy(
                "LINK_LOST_WARNING: the warning names the orders waiting on the link, so it waits for one",
            ),
        ],
    ),
    row(
        "LinkTickUnchanged",
        On::LinkTick,
        &[W::LostTooLong(false)],
        &[],
        &[],
        &[
            LINK_STATE,
            Basis::Adapter("a tick changes the link only to warn of a long loss"),
        ],
    ),
    // Waiting: an order, on a link change
    row(
        "OrderLinkChangeRestart",
        On::LinkChange,
        &[W::Link(&[LinkIs::Up, LinkIs::Unknown, LinkIs::Unmodeled])],
        &[C::StartReads],
        &[],
        &[
            LINK_STATE,
            WINDOW,
            Basis::Assumed(P_1101),
            OUTAGE_HELD,
            Basis::Policy(
                "READ_LIMIT: a link change starts a new limit, as reads before it no longer count",
            ),
        ],
    ),
    row(
        "OrderLinkChangeHeld",
        On::LinkChange,
        &[W::Link(&[LinkIs::Lost])],
        &[C::ToAwaitingRestore],
        &[],
        &[LINK_STATE, OUTAGE_HELD],
    ),
    // Waiting: an order, on a tick
    row(
        "OrderTickGiveUp",
        On::OrderTick,
        &[
            W::ReadInFlight(false),
            W::ReadsDelayed(false),
            W::Due(&[DueIs::PastLimit]),
            W::Phase(&[
                PhaseIs::AwaitingRead,
                PhaseIs::AbsentOnce,
                PhaseIs::CancelSent,
            ]),
        ],
        &[C::ToGaveUp],
        &[D::Error(Say::GaveUp)],
        &[OUTAGE_HELD, Basis::Policy("READ_LIMIT")],
    ),
    row(
        "OrderTickGiveUpApiPending",
        On::OrderTick,
        &[
            W::ReadInFlight(false),
            W::ReadsDelayed(false),
            W::Due(&[DueIs::PastLimit]),
            W::Phase(&[PhaseIs::ListedApiPending]),
        ],
        &[C::ToGaveUp],
        &[D::Error(Say::GaveUpApiPending)],
        &[
            Basis::Assumed(P_LISTED_API_PENDING),
            Basis::Policy("READ_LIMIT"),
        ],
    ),
    row(
        "OrderTickReadDue",
        On::OrderTick,
        &[
            W::ReadInFlight(false),
            W::ReadsDelayed(false),
            W::Due(&[DueIs::WithinLimit]),
        ],
        &[C::MarkReading],
        &[],
        &[
            Basis::Fact(
                "orders.md: Order and execution lists during an internet cut: TWS re-sent the open orders 2 s before the 1102",
            ),
            Basis::Policy("FIRST_READ and SECOND_READ"),
        ],
    ),
    row(
        "OrderTickNotDue",
        On::OrderTick,
        &[
            W::ReadInFlight(false),
            W::ReadsDelayed(false),
            W::Due(&[DueIs::NotDue]),
        ],
        &[],
        &[],
        &[Basis::Adapter("the order's read is not due")],
    ),
    row(
        "OrderTickWaitsForRead",
        On::OrderTick,
        &[W::ReadInFlight(true)],
        &[],
        &[],
        &[Basis::Adapter("one read at a time")],
    ),
    row(
        "OrderTickWaitsForDelay",
        On::OrderTick,
        &[W::ReadInFlight(false), W::ReadsDelayed(true)],
        &[],
        &[],
        &[RETRY],
    ),
    // Waiting: the reads, when the session starts and on a tick
    row(
        "ReadsSessionStarted",
        On::SessionStart,
        &[],
        &[C::RestartOrders],
        &[],
        &[Basis::Adapter(
            "the session starts a new unconfirmed orders task, so a read the last task left in flight is discarded and every order's reads start again",
        )],
    ),
    row(
        "ReadsTickInFlight",
        On::ReadsTick,
        &[W::ReadInFlight(true)],
        &[],
        &[],
        &[Basis::Adapter("one read at a time")],
    ),
    row(
        "ReadsTickDelayed",
        On::ReadsTick,
        &[W::ReadInFlight(false), W::ReadsDelayed(true)],
        &[],
        &[],
        &[RETRY],
    ),
    row(
        "ReadsTickStart",
        On::ReadsTick,
        &[
            W::ReadInFlight(false),
            W::ReadsDelayed(false),
            W::OrdersDue(true),
        ],
        &[C::ReadStarted],
        &[D::ReadOrderLists],
        &[Basis::Adapter("one read judges every order due")],
    ),
    row(
        "ReadsTickNoneDue",
        On::ReadsTick,
        &[
            W::ReadInFlight(false),
            W::ReadsDelayed(false),
            W::OrdersDue(false),
        ],
        &[],
        &[],
        &[Basis::Adapter("no order's read is due")],
    ),
    // Read: an order's row in a read that was not started for it
    row(
        "OrderListingUnjudged",
        On::ListingUnjudged,
        &[],
        &[],
        &[],
        &[Basis::Adapter(
            "a read judges only the orders it was started for",
        )],
    ),
    // Read: an order's row in a read started for it. Nautilus accepted or filled an order 1104
    // named, or whose cancel drew 10147, after it was marked, so IB's reports of it settle it,
    // whatever the row
    row(
        "OrderListedSettledByReports",
        On::ListingJudged,
        &[W::ListingDecides(false)],
        &[C::Forget],
        &[],
        &[
            Basis::Assumed(P_CREATED_LATER),
            Basis::Assumed(P_FILL_OUTAGE),
        ],
    ),
    row(
        "OrderListedAmbiguous",
        On::ListingJudged,
        &[
            W::ListingDecides(true),
            W::Entry(&[EntryIs::Unconfirmed]),
            W::Listed(&[ListedIs::Ambiguous]),
        ],
        &[C::UnmarkReading],
        &[],
        &[Basis::Adapter(
            "`pending_creation_evidence` cannot settle the row",
        )],
    ),
    // A row that lists the order without saying it works: it was created, so two absent reads
    // around it do not make it a rejected order, and it is read again from the start
    row(
        "OrderListedUnsettled",
        On::ListingJudged,
        &[
            W::ListingDecides(true),
            W::Entry(&[EntryIs::Unconfirmed]),
            W::Listed(&[ListedIs::Unsettled]),
        ],
        &[C::StartReadsKeepingLimit],
        &[],
        &[Basis::Adapter(
            "`order_meaning` reads an open row of a status the context does not read as working as `Unsettled`",
        )],
    ),
    row(
        "OrderListedUnmodeled",
        On::ListingJudged,
        &[W::ListingDecides(true), W::Listed(&[ListedIs::Unmodeled])],
        &[C::UnmarkReading],
        &[D::SpecGap],
        &[Basis::Adapter("ibapi's `OrderStatusKind::Unknown`")],
    ),
    row(
        "OrderListedApiPending",
        On::ListingJudged,
        &[
            W::ListingDecides(true),
            W::Entry(&[EntryIs::Unconfirmed]),
            W::Listed(&[ListedIs::ApiPending]),
        ],
        &[C::ToListedApiPending],
        &[],
        &[
            Basis::Assumed(P_LISTED_API_PENDING),
            Basis::Policy(
                "READ_API_PENDING_DELAY_MAX spaces the reads of an order TWS keeps ApiPending, and READ_LIMIT bounds them",
            ),
        ],
    ),
    row(
        "OrderListedRejected",
        On::ListingJudged,
        &[W::ListingDecides(true), W::Listed(&[ListedIs::Rejected])],
        &[C::Forget],
        &[D::Reject(Why::Listed)],
        &[LISTED_REJECTED, SHARED],
    ),
    row(
        "OrderListedCanceled",
        On::ListingJudged,
        &[W::ListingDecides(true), W::Listed(&[ListedIs::Canceled])],
        &[C::Forget],
        &[D::EmitCanceled],
        &[REPLIES, GATEWAY_FINISHED, SHARED],
    ),
    row(
        "OrderListedFilledUnconfirmed",
        On::ListingJudged,
        &[
            W::ListingDecides(true),
            W::Entry(&[EntryIs::Unconfirmed]),
            W::Listed(&[ListedIs::Filled]),
        ],
        &[C::Forget],
        &[D::Warn(Say::FilledUnconfirmed), D::ClearCleanupMark],
        &[GATEWAY_FINISHED, SHARED, FILLED],
    ),
    row(
        "OrderListedWorkingUnconfirmed",
        On::ListingJudged,
        &[
            W::ListingDecides(true),
            W::Entry(&[EntryIs::Unconfirmed]),
            W::Listed(&[ListedIs::Working]),
        ],
        &[C::Forget],
        &[],
        &[
            Basis::Assumed(P_CREATED_LATER),
            Basis::Assumed(P_LOCATE_HELD),
        ],
    ),
    row(
        "OrderListedAbsentOnce",
        On::ListingJudged,
        &[
            W::ListingDecides(true),
            W::Entry(&[EntryIs::Unconfirmed]),
            W::Listed(&[ListedIs::Absent]),
            W::AbsentLastRead(false),
        ],
        &[C::ToAbsentOnce],
        &[],
        &[
            Basis::Policy("SECOND_READ"),
            Basis::Assumed(P_TWO_READS),
            Basis::Assumed(P_HELD_REPLY_ORDER),
        ],
    ),
    row(
        "OrderListedAbsentTwice",
        On::ListingJudged,
        &[
            W::ListingDecides(true),
            W::Entry(&[EntryIs::Unconfirmed]),
            W::Listed(&[ListedIs::Absent]),
            W::AbsentLastRead(true),
        ],
        &[C::Forget],
        &[D::Reject(Why::EntryReason)],
        &[
            NAMED,
            Basis::Assumed(P_TWO_READS),
            Basis::Assumed(P_HELD_REPLY_ORDER),
        ],
    ),
    row(
        "OrderListedFilledLinked",
        On::ListingJudged,
        &[W::Entry(&[EntryIs::Linked]), W::Listed(&[ListedIs::Filled])],
        &[C::Forget],
        &[D::Warn(Say::FilledLinked), D::ClearCleanupMark],
        &[RELEASED, Basis::Assumed(P_RELEASED_LISTED), SHARED, FILLED],
    ),
    // A Linked order whose cancel drew 10147 needs two reads that list it nowhere
    row(
        "OrderListedLinkedAbsentOnce",
        On::ListingJudged,
        &[
            W::Entry(&[EntryIs::Linked]),
            W::LinkedNotFound(true),
            W::Listed(&[ListedIs::Absent]),
            W::AbsentLastRead(false),
        ],
        &[C::ToAbsentOnce],
        &[],
        &[
            Basis::Policy("SECOND_READ"),
            Basis::Assumed(P_TWO_READS),
            Basis::Assumed(P_HELD_REPLY_ORDER),
        ],
    ),
    row(
        "OrderListedLinkedAbsentTransmitted",
        On::ListingJudged,
        &[
            W::Entry(&[EntryIs::Linked]),
            W::LinkedNotFound(true),
            W::Listed(&[ListedIs::Absent]),
            W::AbsentLastRead(true),
            W::LinkedTransmitted(true),
        ],
        &[C::Forget],
        &[D::Error(Say::ReportedNotFound), D::ClearCleanupMark],
        &[
            Basis::Assumed(P_TRANSMITTED_NOT_FOUND),
            Basis::Assumed(P_HELD_REPLY_ORDER),
        ],
    ),
    row(
        "OrderListedLinkedAbsentTwice",
        On::ListingJudged,
        &[
            W::Entry(&[EntryIs::Linked]),
            W::LinkedNotFound(true),
            W::Listed(&[ListedIs::Absent]),
            W::AbsentLastRead(true),
            W::LinkedTransmitted(false),
        ],
        &[C::Forget],
        &[D::Reject(Why::LinkedNotFound)],
        &[REFUSALS, Basis::Assumed(P_HELD_REPLY_ORDER)],
    ),
    row(
        "OrderListedLinkedAbsentDeferred",
        On::ListingJudged,
        &[
            W::Entry(&[EntryIs::Linked]),
            W::LinkedNotFound(false),
            W::Listed(&[ListedIs::Absent]),
            W::StrategyCancel(true),
        ],
        &[C::StartReadsKeepingLimit],
        &[],
        &[DEFERRED, Basis::Assumed(P_STRATEGY_ANSWERED), WEDGE],
    ),
    // The cleanup mark stays: it remembers the order was held, so a late discard still rejects it
    row(
        "OrderListedLinkedAbsentExhausted",
        On::ListingJudged,
        &[
            W::Entry(&[EntryIs::Linked]),
            W::LinkedNotFound(false),
            W::Listed(&[ListedIs::Absent]),
            W::StrategyCancel(false),
            W::LinkedCancelsAtCap(true),
            W::LinkedTransmitted(false),
        ],
        &[C::Forget],
        &[D::Error(Say::Exhausted)],
        &[Basis::Policy("LINKED_CANCEL_ATTEMPTS"), WEDGE, WEDGE_PROBE],
    ),
    row(
        "OrderListedLinkedAbsentExhaustedTransmitted",
        On::ListingJudged,
        &[
            W::Entry(&[EntryIs::Linked]),
            W::LinkedNotFound(false),
            W::Listed(&[ListedIs::Absent]),
            W::StrategyCancel(false),
            W::LinkedCancelsAtCap(true),
            W::LinkedTransmitted(true),
        ],
        &[C::Forget],
        &[D::Error(Say::Exhausted), D::ClearCleanupMark],
        &[Basis::Policy("LINKED_CANCEL_ATTEMPTS"), WEDGE, WEDGE_PROBE],
    ),
    row(
        "OrderListedLinkedAbsentCancel",
        On::ListingJudged,
        &[
            W::Entry(&[EntryIs::Linked]),
            W::LinkedNotFound(false),
            W::Listed(&[ListedIs::Absent]),
            W::StrategyCancel(false),
            W::LinkedCancelsAtCap(false),
        ],
        &[C::CountCancelSent],
        &[
            D::Warn(Say::Cancelling),
            D::MarkCleanupCancel,
            D::SendCancel,
        ],
        &[HELD],
    ),
    // A row that shows a Linked order neither working nor finished: only a cancel discards a held
    // order, so it is cancelled as when listed nowhere
    row(
        "OrderListedLinkedInconclusiveDeferred",
        On::ListingJudged,
        &[
            W::Entry(&[EntryIs::Linked]),
            W::Listed(&[ListedIs::ApiPending, ListedIs::Ambiguous]),
            W::StrategyCancel(true),
        ],
        &[C::StartReadsKeepingLimit],
        &[],
        &[DEFERRED, Basis::Assumed(P_STRATEGY_ANSWERED), WEDGE],
    ),
    row(
        "OrderListedLinkedInconclusiveExhausted",
        On::ListingJudged,
        &[
            W::Entry(&[EntryIs::Linked]),
            W::Listed(&[ListedIs::ApiPending, ListedIs::Ambiguous]),
            W::StrategyCancel(false),
            W::LinkedCancelsAtCap(true),
            W::LinkedTransmitted(false),
        ],
        &[C::Forget],
        &[D::Error(Say::Exhausted)],
        &[Basis::Policy("LINKED_CANCEL_ATTEMPTS"), WEDGE, WEDGE_PROBE],
    ),
    row(
        "OrderListedLinkedInconclusiveExhaustedTransmitted",
        On::ListingJudged,
        &[
            W::Entry(&[EntryIs::Linked]),
            W::Listed(&[ListedIs::ApiPending, ListedIs::Ambiguous]),
            W::StrategyCancel(false),
            W::LinkedCancelsAtCap(true),
            W::LinkedTransmitted(true),
        ],
        &[C::Forget],
        &[D::Error(Say::Exhausted), D::ClearCleanupMark],
        &[Basis::Policy("LINKED_CANCEL_ATTEMPTS"), WEDGE, WEDGE_PROBE],
    ),
    row(
        "OrderListedLinkedInconclusiveCancel",
        On::ListingJudged,
        &[
            W::Entry(&[EntryIs::Linked]),
            W::Listed(&[ListedIs::ApiPending, ListedIs::Ambiguous]),
            W::StrategyCancel(false),
            W::LinkedCancelsAtCap(false),
        ],
        &[C::CountCancelSent],
        &[
            D::Warn(Say::Cancelling),
            D::MarkCleanupCancel,
            D::SendCancel,
        ],
        &[
            HELD,
            Basis::Assumed(P_LINKED_API_PENDING),
            Basis::Adapter(
                "`pending_creation_evidence` cannot settle an ambiguous row, which cannot show the order gone",
            ),
        ],
    ),
    row(
        "OrderListedLinkedWorkingDeferred",
        On::ListingJudged,
        &[
            W::Entry(&[EntryIs::Linked]),
            W::Listed(&[ListedIs::Working, ListedIs::Unsettled]),
            W::StrategyCancel(true),
        ],
        &[C::MarkTransmitted, C::StartReadsKeepingLimit],
        &[],
        &[
            DEFERRED,
            Basis::Assumed(P_STRATEGY_ANSWERED),
            WEDGE,
            Basis::Assumed(P_LOCATE_HELD),
        ],
    ),
    row(
        "OrderListedLinkedWorkingExhausted",
        On::ListingJudged,
        &[
            W::Entry(&[EntryIs::Linked]),
            W::Listed(&[ListedIs::Working, ListedIs::Unsettled]),
            W::StrategyCancel(false),
            W::LinkedCancelsAtCap(true),
        ],
        &[C::Forget],
        &[D::Error(Say::Exhausted), D::ClearCleanupMark],
        &[
            Basis::Policy("LINKED_CANCEL_ATTEMPTS"),
            WEDGE,
            WEDGE_PROBE,
            Basis::Assumed(P_LOCATE_HELD),
        ],
    ),
    row(
        "OrderListedLinkedWorkingCancel",
        On::ListingJudged,
        &[
            W::Entry(&[EntryIs::Linked]),
            W::Listed(&[ListedIs::Working, ListedIs::Unsettled]),
            W::StrategyCancel(false),
            W::LinkedCancelsAtCap(false),
        ],
        &[C::MarkTransmitted, C::CountCancelSent],
        &[
            D::Warn(Say::Cancelling),
            D::MarkCleanupCancel,
            D::SendCancel,
        ],
        &[
            RELEASED,
            Basis::Assumed(P_RELEASED_LISTED),
            Basis::Assumed(P_LOCATE_HELD),
        ],
    ),
    // Read: the reads, once every order's row has been stepped
    row(
        "ReadsResultStale",
        On::ReadsResult,
        &[W::ReadInFlight(false)],
        &[],
        &[],
        &[Basis::Adapter("a link change discarded the read")],
    ),
    row(
        "ReadsResultAmbiguous",
        On::ReadsResult,
        &[W::ReadInFlight(true), W::AmbiguousRows(true)],
        &[C::ReadsDelayed],
        &[],
        &[
            Basis::Adapter(
                "`pending_creation_evidence` cannot settle a row, or `order_meaning` leaves a listed row unsettled",
            ),
            RETRY,
        ],
    ),
    row(
        "ReadsResultDone",
        On::ReadsResult,
        &[W::ReadInFlight(true), W::AmbiguousRows(false)],
        &[C::ReadDone],
        &[],
        &[Basis::Adapter(
            "`pending_creation_evidence` settled every row",
        )],
    ),
    row(
        "ReadsFailureStale",
        On::ReadsFailure,
        &[W::ReadInFlight(false)],
        &[],
        &[],
        &[Basis::Adapter("a link change discarded the read")],
    ),
    row(
        "ReadsFailureFirst",
        On::ReadsFailure,
        &[W::ReadInFlight(true), W::ReadsFailing(false)],
        &[C::ReadsCleared, C::ReadsDelayed, C::ReadsFailing],
        &[D::Warn(Say::ReadsFailing)],
        &[
            OUTAGE_HELD,
            RETRY,
            Basis::Policy(
                "one warning per run of failed reads; the orders' errors on giving up close it",
            ),
        ],
    ),
    row(
        "ReadsFailureAgain",
        On::ReadsFailure,
        &[W::ReadInFlight(true), W::ReadsFailing(true)],
        &[C::ReadsCleared, C::ReadsDelayed],
        &[],
        &[OUTAGE_HELD, RETRY],
    ),
    // Cancels and their answers: a cancel the machine asked for that was not sent
    row(
        "OrderUnsentUntracked",
        On::CancelNotSent,
        &[W::Entry(&[EntryIs::None])],
        &[],
        &[D::ClearCleanupMark],
        &[Basis::Adapter("the machine holds no such order")],
    ),
    row(
        "OrderUnsentUnconfirmed",
        On::CancelNotSent,
        &[W::Entry(&[EntryIs::Unconfirmed])],
        &[],
        &[D::ClearCleanupMark, D::SpecGap],
        &[Basis::NotReachable(
            "the machine sends cancels only for Linked orders",
        )],
    ),
    row(
        "OrderUnsentResent",
        On::CancelNotSent,
        &[
            W::Entry(&[EntryIs::Linked]),
            W::Phase(&[PhaseIs::CancelSent]),
        ],
        &[C::UncountUnsentCancel],
        &[D::ClearCleanupMark],
        &[Basis::Policy(
            "LINKED_CANCEL_ATTEMPTS counts cancels TWS could answer, and the read 5 s after the cancel decides again",
        )],
    ),
    row(
        "OrderUnsentUncounted",
        On::CancelNotSent,
        &[
            W::Entry(&[EntryIs::Linked]),
            W::Phase(&[
                PhaseIs::AwaitingRestore,
                PhaseIs::AwaitingRead,
                PhaseIs::AbsentOnce,
                PhaseIs::ListedApiPending,
                PhaseIs::GaveUp,
            ]),
        ],
        &[C::UncountCancel],
        &[D::ClearCleanupMark],
        &[Basis::Policy(
            "LINKED_CANCEL_ATTEMPTS counts cancels TWS could answer",
        )],
    ),
    // Cancels and their answers: a cleanup cancel about to be sent, which waits for a strategy
    // cancel that went pending, or for the restore of a link lost, since the read asked for it,
    // and is dropped for an order the machine no longer holds
    row(
        "OrderCancelDue",
        On::CancelDue,
        &[
            W::StrategyCancel(false),
            W::Entry(&[EntryIs::Linked]),
            W::Link(&[LinkIs::Up, LinkIs::Unknown, LinkIs::Unmodeled]),
        ],
        &[],
        &[D::CancelNow],
        &[HELD],
    ),
    row(
        "OrderCancelDueHeld",
        On::CancelDue,
        &[
            W::StrategyCancel(false),
            W::Entry(&[EntryIs::Linked]),
            W::Link(&[LinkIs::Lost]),
        ],
        &[C::UncountCancel, C::ToAwaitingRestore],
        &[D::ClearCleanupMark],
        &[
            LINK_STATE,
            OUTAGE_HELD,
            Basis::Policy(
                "a cleanup cancel waits for the restore, as the reads do; LINKED_CANCEL_ATTEMPTS counts cancels TWS could answer, and the reads after the restore decide again",
            ),
        ],
    ),
    row(
        "OrderCancelDueDeferred",
        On::CancelDue,
        &[
            W::StrategyCancel(true),
            W::Entry(&[EntryIs::Linked]),
            W::Phase(&[PhaseIs::CancelSent]),
        ],
        &[C::UncountUnsentCancel],
        &[D::ClearCleanupMark],
        &[
            DEFERRED,
            Basis::Policy(
                "LINKED_CANCEL_ATTEMPTS counts cancels TWS could answer, and the read 5 s after the deferred cancel decides again",
            ),
        ],
    ),
    row(
        "OrderCancelDueDeferredRestarted",
        On::CancelDue,
        &[
            W::StrategyCancel(true),
            W::Entry(&[EntryIs::Linked]),
            W::Phase(&[
                PhaseIs::AwaitingRestore,
                PhaseIs::AwaitingRead,
                PhaseIs::AbsentOnce,
                PhaseIs::ListedApiPending,
                PhaseIs::GaveUp,
            ]),
        ],
        &[C::UncountCancel],
        &[D::ClearCleanupMark],
        &[
            DEFERRED,
            Basis::Policy("LINKED_CANCEL_ATTEMPTS counts cancels TWS could answer"),
        ],
    ),
    row(
        "OrderCancelDueUntracked",
        On::CancelDue,
        &[W::Entry(&[EntryIs::None])],
        &[],
        &[D::ClearCleanupMark],
        &[Basis::Adapter(
            "the machine holds no such order: it closed, or an answer settled it, since the read asked for the cancel",
        )],
    ),
    row(
        "OrderCancelDueUnconfirmed",
        On::CancelDue,
        &[W::Entry(&[EntryIs::Unconfirmed])],
        &[],
        &[D::ClearCleanupMark, D::SpecGap],
        &[Basis::NotReachable(
            "the machine sends cancels only for Linked orders",
        )],
    ),
    // Cancels and their answers: a refused cancel of the strategy's
    row(
        "OrderRefusedStrategyNotFoundRestarted",
        On::CancelRefused,
        &[
            W::StrategyCancel(true),
            W::Reply(&[ReplyIs::NotFound]),
            W::Accepted(false),
            W::Entry(&[EntryIs::Unconfirmed]),
            W::Phase(&[PhaseIs::GaveUp]),
        ],
        &[C::StartReads],
        &[D::EmitCancelRejected],
        &[
            CANCEL_REPLIES,
            REFUSALS,
            Basis::Policy(
                "READ_LIMIT: a fresh 10147 is new evidence, so its reads get a new limit",
            ),
        ],
    ),
    row(
        "OrderRefusedStrategyNotFoundKept",
        On::CancelRefused,
        &[
            W::StrategyCancel(true),
            W::Reply(&[ReplyIs::NotFound]),
            W::Accepted(false),
            W::Entry(&[EntryIs::Unconfirmed]),
            W::Phase(&[
                PhaseIs::AwaitingRestore,
                PhaseIs::AwaitingRead,
                PhaseIs::AbsentOnce,
                PhaseIs::CancelSent,
                PhaseIs::ListedApiPending,
            ]),
        ],
        &[],
        &[D::EmitCancelRejected],
        &[
            CANCEL_REPLIES,
            REFUSALS,
            Basis::Policy("its reads run already, and an order 1104 named keeps that reason"),
        ],
    ),
    row(
        "OrderRefusedStrategyNotFoundLinked",
        On::CancelRefused,
        &[
            W::StrategyCancel(true),
            W::Reply(&[ReplyIs::NotFound]),
            W::Accepted(false),
            W::Entry(&[EntryIs::Linked]),
        ],
        &[C::MarkNotFound, C::StartReadsKeepingLimit],
        &[D::EmitCancelRejected],
        &[CANCEL_REPLIES, HELD_CHILDREN],
    ),
    row(
        "OrderRefusedStrategyNotFoundAccepted",
        On::CancelRefused,
        &[
            W::StrategyCancel(true),
            W::Reply(&[ReplyIs::NotFound]),
            W::Accepted(true),
        ],
        &[],
        &[D::EmitCancelRejected, D::RunPresenceCheck],
        &[
            CANCEL_REPLIES,
            GATEWAY_FINISHED,
            Basis::Adapter("the presence check resolves an order that is gone"),
        ],
    ),
    // 10148, 161, or another notice that answers the strategy's cancel with no modify pending
    row(
        "OrderRefusedStrategyOther",
        On::CancelRefused,
        &[
            W::StrategyCancel(true),
            W::Reply(&[ReplyIs::InState, ReplyIs::Inconclusive, ReplyIs::Other]),
        ],
        &[],
        &[D::EmitCancelRejected, D::RunPresenceCheck],
        &[
            CANCEL_REPLIES,
            REFUSALS,
            Basis::Adapter("the presence check resolves an order that is gone"),
        ],
    ),
    // A refused cleanup cancel
    row(
        "OrderRefusedCleanupNotFoundLinked",
        On::CancelRefused,
        &[
            W::StrategyCancel(false),
            W::CleanupCancel(true),
            W::Reply(&[ReplyIs::NotFound]),
            W::Accepted(false),
            W::Entry(&[EntryIs::Linked]),
        ],
        &[
            C::MarkNotFound,
            C::CancelsAtLeastOne,
            C::StartReadsKeepingLimit,
        ],
        &[D::ClearCleanupMark],
        &[CANCEL_REPLIES, HELD_CHILDREN, REFUSALS],
    ),
    row(
        "OrderRefusedCleanupNotFoundAccepted",
        On::CancelRefused,
        &[
            W::StrategyCancel(false),
            W::CleanupCancel(true),
            W::Reply(&[ReplyIs::NotFound]),
            W::Accepted(true),
        ],
        &[],
        &[D::ClearCleanupMark],
        &[
            CANCEL_REPLIES,
            GATEWAY_FINISHED,
            Basis::Policy(
                "an order Nautilus accepted is settled by IB's reports of it, so no read judges it",
            ),
        ],
    ),
    row(
        "OrderRefusedCleanupOther",
        On::CancelRefused,
        &[
            W::StrategyCancel(false),
            W::CleanupCancel(true),
            W::Reply(&[ReplyIs::InState, ReplyIs::Inconclusive]),
        ],
        &[],
        &[D::ClearCleanupMark],
        &[CANCEL_REPLIES, REFUSALS],
    ),
    row(
        "OrderRefusedCleanupUnexpected",
        On::CancelRefused,
        &[
            W::StrategyCancel(false),
            W::CleanupCancel(true),
            W::Reply(&[ReplyIs::Other]),
        ],
        &[],
        &[D::SpecGap],
        &[
            CANCEL_REPLIES,
            Basis::NotReachable(
                "the notice handler feeds a cleanup cancel only the replies NotFound, InState, and Inconclusive",
            ),
        ],
    ),
    row(
        "OrderRefusedUnmodeled",
        On::CancelRefused,
        &[W::Reply(&[ReplyIs::Unmodeled])],
        &[],
        &[D::SpecGap],
        &[
            CANCEL_REPLIES,
            Basis::Policy(
                "ibapi's `CancelReply` is non-exhaustive: a reply a later ibapi adds leaves the order, and any cancel pending, as they are until the specification covers it",
            ),
        ],
    ),
    row(
        "OrderRefusedUnpending",
        On::CancelRefused,
        &[
            W::StrategyCancel(false),
            W::CleanupCancel(false),
            W::Reply(&[
                ReplyIs::NotFound,
                ReplyIs::InState,
                ReplyIs::Inconclusive,
                ReplyIs::Other,
            ]),
        ],
        &[],
        &[D::SpecGap],
        &[
            CANCEL_REPLIES,
            Basis::Adapter(
                "the notice handler feeds every reply NotFound, InState, and Inconclusive; with no cancel pending one answers a cancel whose mark the machine cleared",
            ),
            REFUSALS,
        ],
    ),
    // Exit: an order's report
    row(
        "OrderReportedUntracked",
        On::Report,
        &[W::Entry(&[EntryIs::None])],
        &[],
        &[],
        &[Basis::Adapter("the machine holds no such order")],
    ),
    row(
        "OrderReportedApiPending",
        On::Report,
        &[
            W::Entry(&[EntryIs::Unconfirmed, EntryIs::Linked]),
            W::Reported(&[ReportIs::ApiPending]),
        ],
        &[],
        &[],
        &[NAMED, Basis::Assumed(P_API_PENDING_LINK_UP)],
    ),
    row(
        "OrderReportedUnmodeled",
        On::Report,
        &[
            W::Entry(&[EntryIs::Unconfirmed, EntryIs::Linked]),
            W::Reported(&[ReportIs::Unmodeled]),
        ],
        &[],
        &[D::SpecGap],
        &[Basis::Adapter("ibapi's `OrderStatusKind::Unknown`")],
    ),
    row(
        "OrderReportedCancelStatus",
        On::Report,
        &[
            W::Entry(&[EntryIs::Unconfirmed, EntryIs::Linked]),
            W::Reported(&[ReportIs::CancelStatus]),
        ],
        &[],
        &[D::SpecGap],
        &[Basis::NotReachable(
            "`accept_pending_creation_evidence` feeds such a status as `CancelConfirmed`",
        )],
    ),
    row(
        "OrderReportedUnconfirmed",
        On::Report,
        &[
            W::Entry(&[EntryIs::Unconfirmed]),
            W::Reported(&[ReportIs::CanceledOpenOrder, ReportIs::Other]),
        ],
        &[C::Forget],
        &[],
        &[
            Basis::Assumed(P_CREATED_LATER),
            Basis::Assumed(P_FILL_OUTAGE),
        ],
    ),
    row(
        "OrderReportedLinkedCanceled",
        On::Report,
        &[
            W::Entry(&[EntryIs::Linked]),
            W::Reported(&[ReportIs::CanceledOpenOrder]),
        ],
        &[],
        &[],
        &[
            HELD,
            Basis::Policy(
                "an open order listing Cancelled is read as the answer to a cancel, as the status is",
            ),
        ],
    ),
    row(
        "OrderReportedLinkedTransmitted",
        On::Report,
        &[
            W::Entry(&[EntryIs::Linked]),
            W::Reported(&[ReportIs::Other]),
        ],
        &[C::MarkTransmitted],
        &[],
        &[HELD, Basis::Assumed(P_FILL_OUTAGE)],
    ),
    // Exit: a confirmed cancel. An order IB never reported on, and Nautilus never accepted or
    // filled, was held, so its discard rejects it
    row(
        "OrderConfirmedLinkedHeld",
        On::CancelConfirmed,
        &[
            W::Entry(&[EntryIs::Linked]),
            W::LinkedTransmitted(false),
            W::AcceptedOrFilled(false),
        ],
        &[C::Forget],
        &[D::Reject(Why::HeldDiscarded)],
        &[HELD_DISCARD, HELD_PROBE],
    ),
    row(
        "OrderConfirmedLinkedSeen",
        On::CancelConfirmed,
        &[
            W::Entry(&[EntryIs::Linked]),
            W::LinkedTransmitted(false),
            W::AcceptedOrFilled(true),
        ],
        &[C::Forget],
        &[D::EmitAcceptedThenCanceled],
        &[REPLIES, WORKED],
    ),
    row(
        "OrderConfirmedLinkedTransmitted",
        On::CancelConfirmed,
        &[W::Entry(&[EntryIs::Linked]), W::LinkedTransmitted(true)],
        &[C::Forget],
        &[D::EmitAcceptedThenCanceled],
        &[
            REPLIES,
            Basis::Policy("IB reported on the order or listed it working, so it worked"),
        ],
    ),
    // With a cleanup cancel pending, an order Nautilus never accepted or filled was held
    row(
        "OrderConfirmedHeld",
        On::CancelConfirmed,
        &[
            W::Entry(&[EntryIs::None, EntryIs::Unconfirmed]),
            W::CleanupCancel(true),
            W::AcceptedOrFilled(false),
        ],
        &[C::Forget],
        &[D::Reject(Why::HeldDiscarded)],
        &[HELD_DISCARD, HELD_PROBE, HELD_DISCARD_OUTAGE],
    ),
    row(
        "OrderConfirmedCleanupSeen",
        On::CancelConfirmed,
        &[
            W::Entry(&[EntryIs::None, EntryIs::Unconfirmed]),
            W::CleanupCancel(true),
            W::AcceptedOrFilled(true),
        ],
        &[C::Forget],
        &[D::EmitAcceptedThenCanceled],
        &[REPLIES, WORKED],
    ),
    row(
        "OrderConfirmedCanceled",
        On::CancelConfirmed,
        &[
            W::Entry(&[EntryIs::None, EntryIs::Unconfirmed]),
            W::CleanupCancel(false),
        ],
        &[C::Forget],
        &[D::EmitAcceptedThenCanceled],
        &[
            REPLIES,
            Basis::Fact(
                "orders.md: Orders TWS never acknowledges: `ApiPending` and `ApiCancelled` with perm id 0: the cancel of an order TWS never acknowledged drew status ApiCancelled",
            ),
        ],
    ),
    // Exit: an order closed elsewhere
    row(
        "OrderClosedUntracked",
        On::Closed,
        &[W::Entry(&[EntryIs::None])],
        &[],
        &[],
        &[Basis::Adapter("the machine holds no such order")],
    ),
    row(
        "OrderClosed",
        On::Closed,
        &[W::Entry(&[EntryIs::Unconfirmed, EntryIs::Linked])],
        &[C::Forget],
        &[],
        &[Basis::Adapter(
            "`OrderTrackerState::evict_terminal` and `track_order` close it, as does `keep_unconfirmed_cancel` for an order TWS holds with its cancel unconfirmed",
        )],
    ),
];

/// What a transition applies to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Subject {
    Link,
    Reads,
    Order(i32),
}

// What the conditions of a row read: the machine's state and the event as the subject meets it
#[derive(Clone, Copy)]
struct Case<'a> {
    link: Link,
    link_warned: bool,
    link_in: Option<Link>,
    now: tokio::time::Instant,
    read_in_flight: bool,
    reads_delayed: bool,
    reads_failing: bool,
    orders_due: bool,
    orders_await_restore: bool,
    ambiguous_rows: bool,
    entry: Option<Entry>,
    client_order_id: Option<ClientOrderId>,
    due: DueIs,
    facts: OrderFacts,
    report: Option<&'a Report>,
    reply: Option<ReplyIs>,
    message: Option<&'a str>,
    listing: Option<&'a Listing>,
    cleanup_miss: Option<CleanupMissCause>,
}

impl LinkIs {
    fn of(tws: Tws) -> Self {
        match tws {
            Tws::Up => Self::Up,
            Tws::Lost { .. } => Self::Lost,
            Tws::Unknown { .. } => Self::Unknown,
            Tws::Unmodeled => Self::Unmodeled,
        }
    }
}

impl EntryIs {
    fn holds(self, entry: Option<&Entry>) -> bool {
        matches!(
            (self, entry.map(|entry| entry.kind)),
            (Self::None, None)
                | (Self::Unconfirmed, Some(Kind::Unconfirmed(_)))
                | (Self::Linked, Some(Kind::Linked { .. }))
        )
    }
}

impl PhaseIs {
    fn holds(self, phase: Phase) -> bool {
        matches!(
            (self, phase),
            (Self::AwaitingRestore, Phase::AwaitingRestore)
                | (Self::AwaitingRead, Phase::AwaitingRead(_))
                | (Self::AbsentOnce, Phase::AbsentOnce(_))
                | (Self::CancelSent, Phase::CancelSent(_))
                | (Self::ListedApiPending, Phase::ListedApiPending(_))
                | (Self::GaveUp, Phase::GaveUp)
        )
    }
}

impl ReportIs {
    fn of(report: &Report) -> Self {
        use OrderStatusKind as S;

        match report {
            Report::Status(S::ApiPending) | Report::OpenOrder(S::ApiPending) => Self::ApiPending,
            Report::Status(S::Unknown(_)) | Report::OpenOrder(S::Unknown(_)) => Self::Unmodeled,
            Report::Status(S::Cancelled | S::ApiCancelled) => Self::CancelStatus,
            Report::OpenOrder(S::Cancelled | S::ApiCancelled) => Self::CanceledOpenOrder,
            Report::Status(_) | Report::OpenOrder(_) | Report::Execution => Self::Other,
        }
    }
}

impl ReplyIs {
    pub(super) fn of(reply: Option<&CancelReply>) -> Self {
        match reply {
            Some(CancelReply::NotFound) => Self::NotFound,
            Some(CancelReply::InState { .. }) => Self::InState,
            Some(CancelReply::Inconclusive) => Self::Inconclusive,
            Some(CancelReply::Cancelled { .. }) | None => Self::Other,
            Some(_) => Self::Unmodeled,
        }
    }
}

impl When {
    fn holds(self, case: &Case<'_>) -> bool {
        let linked = case.entry.and_then(|entry| match entry.kind {
            Kind::Linked {
                cancels,
                not_found,
                transmitted,
            } => Some((cancels, not_found, transmitted)),
            Kind::Unconfirmed(_) => None,
        });

        match self {
            Self::Link(any) => any.contains(&LinkIs::of(case.link_in.unwrap_or(case.link).tws)),
            Self::LinkChanged(value) => case.link_in.is_some_and(|link| link != case.link) == value,
            Self::LostTooLong(value) => {
                (!case.link_warned
                    && matches!(
                        case.link.tws,
                        Tws::Lost { since }
                            if case.now >= tokio::time::Instant::from_std(since) + LINK_LOST_WARNING
                    ))
                    == value
            }
            Self::OrdersAwaitRestore(value) => case.orders_await_restore == value,
            Self::ReadInFlight(value) => case.read_in_flight == value,
            Self::ReadsDelayed(value) => case.reads_delayed == value,
            Self::ReadsFailing(value) => case.reads_failing == value,
            Self::OrdersDue(value) => case.orders_due == value,
            Self::AmbiguousRows(value) => case.ambiguous_rows == value,
            Self::Entry(any) => any.iter().any(|is| is.holds(case.entry.as_ref())),
            Self::Phase(any) => case
                .entry
                .is_some_and(|entry| any.iter().any(|is| is.holds(entry.phase))),
            Self::AbsentLastRead(value) => case
                .entry
                .is_some_and(|entry| matches!(entry.phase, Phase::AbsentOnce(_)) == value),
            Self::ListingDecides(value) => {
                listing_decides(case.entry.as_ref(), case.facts) == value
            }
            Self::LinkedNotFound(value) => {
                linked.is_some_and(|(_, not_found, _)| not_found == value)
            }
            Self::LinkedTransmitted(value) => {
                linked.is_some_and(|(_, _, transmitted)| transmitted == value)
            }
            Self::LinkedCancelsAtCap(value) => {
                linked.is_some_and(|(cancels, _, _)| (cancels >= LINKED_CANCEL_ATTEMPTS) == value)
            }
            Self::Accepted(value) => case.facts.accepted == value,
            Self::AcceptedOrFilled(value) => (case.facts.accepted || case.facts.has_fills) == value,
            Self::StrategyCancel(value) => case.facts.strategy_cancel_pending == value,
            Self::CleanupCancel(value) => case.facts.cleanup_cancel_pending == value,
            Self::Reported(any) => case
                .report
                .is_some_and(|report| any.contains(&ReportIs::of(report))),
            Self::Reply(any) => case.reply.is_some_and(|reply| any.contains(&reply)),
            Self::Listed(any) => case
                .listing
                .is_some_and(|listing| any.contains(&ListedIs::of(listing, case.facts))),
            Self::Due(any) => any.contains(&case.due),
        }
    }
}

impl Transition {
    fn matches(&self, on: On, case: &Case<'_>) -> bool {
        self.on == on && self.when.iter().all(|when| when.holds(case))
    }
}

// The details of an order event its case carries
#[derive(Clone, Copy, Default)]
struct OrderInput<'a> {
    link: Option<Link>,
    client_order_id: Option<ClientOrderId>,
    facts: OrderFacts,
    report: Option<&'a Report>,
    reply: Option<ReplyIs>,
    message: Option<&'a str>,
    listing: Option<&'a Listing>,
    cleanup_miss: Option<CleanupMissCause>,
}

/// The orders IB may never have created and the orders of linked lists sent in part, with
/// TWS's link to IB.
#[derive(Clone, Debug)]
pub(super) struct UnconfirmedOrders {
    pub(super) link: Link,
    /// Whether the orders waiting on the current loss of the link were logged.
    pub(super) link_warned: bool,
    pub(super) entries: AHashMap<i32, Entry>,
    pub(super) read_in_flight: bool,
    pub(super) not_before: Option<tokio::time::Instant>,
    pub(super) retry_delay: Duration,
    pub(super) reads_failing: bool,
}

impl Default for UnconfirmedOrders {
    // The link is unknown until the first snapshot, which connect steps before any order can
    // enter, so no row reads this one
    fn default() -> Self {
        Self {
            link: Link {
                tws: Tws::Unknown {
                    since: tokio::time::Instant::now().into_std(),
                },
                session: 0,
                epoch: 0,
            },
            link_warned: false,
            entries: AHashMap::new(),
            read_in_flight: false,
            not_before: None,
            retry_delay: READ_RETRY_DELAY,
            reads_failing: false,
        }
    }
}

impl UnconfirmedOrders {
    pub(super) fn contains(&self, order_id: i32) -> bool {
        self.entries.contains_key(&order_id)
    }

    /// Returns when the machine next needs a [`Event::Tick`].
    pub(super) fn next_wake(&self) -> Option<tokio::time::Instant> {
        let reads = if self.read_in_flight {
            None
        } else {
            self.entries
                .values()
                .filter_map(Entry::due)
                .min()
                .map(|due| {
                    self.not_before
                        .map_or(due, |not_before| due.max(not_before))
                })
        };
        let awaiting_restore = self
            .entries
            .values()
            .any(|entry| entry.phase == Phase::AwaitingRestore);
        let link = match self.link.tws {
            Tws::Lost { since } if awaiting_restore && !self.link_warned => {
                Some(tokio::time::Instant::from_std(since) + LINK_LOST_WARNING)
            }
            Tws::Up | Tws::Lost { .. } | Tws::Unknown { .. } | Tws::Unmodeled => None,
        };
        reads.into_iter().chain(link).min()
    }

    /// Applies `event` at `now` and returns the actions to perform, in order.
    #[must_use]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "callers hand the event over; the transitions borrow its parts"
    )]
    pub(super) fn step(&mut self, event: Event, now: tokio::time::Instant) -> Vec<Action> {
        let mut actions = Vec::new();
        let input = OrderInput::default();

        match &event {
            Event::Connected => {
                self.run(On::SessionStart, Subject::Reads, input, now, &mut actions);
            }
            Event::Link(link) => {
                let input = OrderInput {
                    link: Some(*link),
                    ..input
                };
                self.run(On::Link, Subject::Link, input, now, &mut actions);
            }
            Event::NamedPending(orders) => {
                for &(order_id, client_order_id) in orders {
                    let input = OrderInput {
                        client_order_id: Some(client_order_id),
                        ..input
                    };
                    self.run(
                        On::Named,
                        Subject::Order(order_id),
                        input,
                        now,
                        &mut actions,
                    );
                }
            }
            Event::CancelRefused {
                order_id,
                client_order_id,
                reply,
                message,
                facts,
            } => {
                let input = OrderInput {
                    client_order_id: Some(*client_order_id),
                    facts: *facts,
                    reply: Some(*reply),
                    message: Some(message),
                    ..input
                };
                self.run(
                    On::CancelRefused,
                    Subject::Order(*order_id),
                    input,
                    now,
                    &mut actions,
                );
            }
            Event::LinkedCleanupMissed(orders) => {
                for order in orders {
                    let input = OrderInput {
                        client_order_id: Some(order.client_order_id),
                        facts: order.facts,
                        cleanup_miss: Some(order.cause),
                        ..input
                    };
                    let subject = Subject::Order(order.order_id);
                    self.run(On::CleanupMissed, subject, input, now, &mut actions);
                }
            }
            Event::OrderReported { order_id, report } => {
                let input = OrderInput {
                    report: Some(report),
                    ..input
                };
                self.run(
                    On::Report,
                    Subject::Order(*order_id),
                    input,
                    now,
                    &mut actions,
                );
            }
            Event::OrderClosed(order_id) => {
                self.run(
                    On::Closed,
                    Subject::Order(*order_id),
                    input,
                    now,
                    &mut actions,
                );
            }
            Event::CancelConfirmed { order_id, facts } => {
                let input = OrderInput {
                    facts: *facts,
                    ..input
                };
                let subject = Subject::Order(*order_id);
                self.run(On::CancelConfirmed, subject, input, now, &mut actions);
            }
            Event::CancelDue { order_id, facts } => {
                let input = OrderInput {
                    facts: *facts,
                    ..input
                };
                let subject = Subject::Order(*order_id);
                self.run(On::CancelDue, subject, input, now, &mut actions);
            }
            Event::CancelFailed(order_id) => {
                self.run(
                    On::CancelNotSent,
                    Subject::Order(*order_id),
                    input,
                    now,
                    &mut actions,
                );
            }
            Event::ListsRead(reads) => {
                let ambiguous_rows = reads.iter().any(|read| {
                    let entry = self.entries.get(&read.order_id);
                    entry
                        .and_then(Entry::reads)
                        .is_some_and(|reads| reads.reading)
                        && leaves_unsettled(entry, read)
                });
                let reads_case = Case {
                    ambiguous_rows,
                    ..self.case_with_orders(now)
                };

                for read in reads {
                    let input = OrderInput {
                        facts: read.facts,
                        listing: Some(&read.listing),
                        ..input
                    };
                    let judged = self
                        .entries
                        .get(&read.order_id)
                        .and_then(Entry::reads)
                        .is_some_and(|reads| reads.reading);
                    let on = if judged {
                        On::ListingJudged
                    } else {
                        On::ListingUnjudged
                    };
                    self.run(on, Subject::Order(read.order_id), input, now, &mut actions);
                }
                self.apply_row(
                    On::ReadsResult,
                    Subject::Reads,
                    reads_case,
                    input,
                    &mut actions,
                );
            }
            Event::ReadFailed(error) => {
                let input = OrderInput {
                    message: Some(error),
                    ..input
                };
                self.run(On::ReadsFailure, Subject::Reads, input, now, &mut actions);
            }
            Event::Tick => {
                self.run(On::LinkTick, Subject::Link, input, now, &mut actions);
                let reads_case = self.case_with_orders(now);

                for order_id in self.order_ids() {
                    self.run(
                        On::OrderTick,
                        Subject::Order(order_id),
                        input,
                        now,
                        &mut actions,
                    );
                }
                self.apply_row(
                    On::ReadsTick,
                    Subject::Reads,
                    reads_case,
                    input,
                    &mut actions,
                );
            }
        }
        actions
    }

    fn order_ids(&self) -> Vec<i32> {
        let mut order_ids: Vec<_> = self.entries.keys().copied().collect();
        order_ids.sort_unstable();
        order_ids
    }

    // The case of the link and the reads at `now`, without the conditions over all orders
    fn case(&self, now: tokio::time::Instant) -> Case<'static> {
        Case {
            link: self.link,
            link_warned: self.link_warned,
            link_in: None,
            now,
            read_in_flight: self.read_in_flight,
            reads_delayed: self.not_before.is_some_and(|at| now < at),
            reads_failing: self.reads_failing,
            orders_due: false,
            orders_await_restore: false,
            ambiguous_rows: false,
            entry: None,
            client_order_id: None,
            due: DueIs::NotDue,
            facts: OrderFacts::default(),
            report: None,
            reply: None,
            message: None,
            listing: None,
            cleanup_miss: None,
        }
    }

    // The case of the link and the reads at `now`, with the conditions over all orders, which
    // only the link and the reads read
    fn case_with_orders(&self, now: tokio::time::Instant) -> Case<'static> {
        let idle = !self.read_in_flight && self.not_before.is_none_or(|at| now >= at);
        Case {
            orders_due: idle
                && self
                    .entries
                    .values()
                    .any(|entry| self.due(entry, now) == DueIs::WithinLimit),
            orders_await_restore: self
                .entries
                .values()
                .any(|entry| entry.phase == Phase::AwaitingRestore),
            ..self.case(now)
        }
    }

    fn due(&self, entry: &Entry, now: tokio::time::Instant) -> DueIs {
        let (Some(due), Some(reads)) = (entry.due(), entry.reads()) else {
            return DueIs::NotDue;
        };
        let due = self
            .not_before
            .map_or(due, |not_before| due.max(not_before));

        if due > now {
            DueIs::NotDue
        } else if due > reads.limit_base + READ_LIMIT {
            DueIs::PastLimit
        } else {
            DueIs::WithinLimit
        }
    }

    // When reads of an order marked now count from: now while the link is up, the end of the
    // window while it is unknown, the window after now while it is unmodeled, and `None` while it
    // is lost
    fn read_base(&self, now: tokio::time::Instant) -> Option<tokio::time::Instant> {
        match self.link.tws {
            Tws::Up => Some(now),
            Tws::Lost { .. } => None,
            Tws::Unknown { since } => {
                Some((tokio::time::Instant::from_std(since) + SESSION_LINK_WAIT).max(now))
            }
            Tws::Unmodeled => Some(now + SESSION_LINK_WAIT),
        }
    }

    // Steps `subject` with the case of the machine as it stands
    fn run(
        &mut self,
        on: On,
        subject: Subject,
        input: OrderInput<'_>,
        now: tokio::time::Instant,
        actions: &mut Vec<Action>,
    ) {
        let case = match subject {
            Subject::Link | Subject::Reads => Case {
                link_in: input.link,
                message: input.message,
                ..self.case_with_orders(now)
            },
            Subject::Order(order_id) => self.order_case(order_id, input, now),
        };
        self.apply_row(on, subject, case, input, actions);
    }

    // The case of an order event: the link and the reads at `now`, the order's entry, and the
    // details the event carries
    fn order_case<'a>(
        &self,
        order_id: i32,
        input: OrderInput<'a>,
        now: tokio::time::Instant,
    ) -> Case<'a> {
        let entry = self.entries.get(&order_id).copied();
        Case {
            entry,
            client_order_id: input
                .client_order_id
                .or(entry.map(|entry| entry.client_order_id)),
            due: entry.map_or(DueIs::NotDue, |entry| self.due(&entry, now)),
            facts: input.facts,
            report: input.report,
            reply: input.reply,
            message: input.message,
            listing: input.listing,
            cleanup_miss: input.cleanup_miss,
            ..self.case(now)
        }
    }

    // Applies the row of `on` whose conditions hold in `case`; the conditions of the rows of one
    // `On` never hold together, so the first found is the only one
    fn apply_row(
        &mut self,
        on: On,
        subject: Subject,
        case: Case<'_>,
        input: OrderInput<'_>,
        actions: &mut Vec<Action>,
    ) {
        let Some(row) = TRANSITIONS.iter().find(|row| row.matches(on, &case)) else {
            actions.push(self.gap(None, on, subject, &case));
            return;
        };
        actions.extend(
            row.actions
                .iter()
                .map(|action| self.act(row, *action, on, subject, &case)),
        );

        for change in row.next {
            self.apply(*change, subject, input, case.now);
        }

        if row.next.contains(&Change::RestartOrders) {
            for order_id in self.order_ids() {
                let input = OrderInput::default();
                self.run(
                    On::LinkChange,
                    Subject::Order(order_id),
                    input,
                    case.now,
                    actions,
                );
            }
        }
    }

    fn apply(
        &mut self,
        change: Change,
        subject: Subject,
        input: OrderInput<'_>,
        now: tokio::time::Instant,
    ) {
        match change {
            Change::TakeLink => {
                if let Some(link) = input.link {
                    self.link = link;
                    self.link_warned = false;
                }
            }
            Change::LinkWarned => self.link_warned = true,
            Change::RestartOrders | Change::ReadDone => {
                self.read_in_flight = false;
                self.not_before = None;
                self.retry_delay = READ_RETRY_DELAY;
                self.reads_failing = false;
            }
            Change::ReadStarted => self.read_in_flight = true,
            Change::ReadsFailing => self.reads_failing = true,
            Change::ReadsDelayed => {
                self.read_in_flight = false;
                self.not_before = Some(now + self.retry_delay);
                self.retry_delay = (self.retry_delay * 2).min(READ_RETRY_DELAY_MAX);
            }
            Change::ReadsCleared => {
                for reads in self.entries.values_mut().filter_map(Entry::reads_mut) {
                    reads.reading = false;
                }
            }
            Change::Enter(new) => {
                let (Subject::Order(order_id), Some(client_order_id)) =
                    (subject, input.client_order_id)
                else {
                    return;
                };
                let kind = match new {
                    NewEntry::Unconfirmed(reason) => Kind::Unconfirmed(reason),
                    NewEntry::Linked => Kind::Linked {
                        cancels: 0,
                        not_found: false,
                        transmitted: false,
                    },
                    NewEntry::LinkedNotFound => Kind::Linked {
                        cancels: 1,
                        not_found: true,
                        transmitted: false,
                    },
                };
                let phase = self.restarted(now);
                self.entries.insert(
                    order_id,
                    Entry {
                        client_order_id,
                        kind,
                        phase,
                    },
                );
            }
            Change::Forget => {
                if let Subject::Order(order_id) = subject {
                    self.entries.remove(&order_id);
                }
            }
            Change::StartReads
            | Change::StartReadsKeepingLimit
            | Change::ToAwaitingRestore
            | Change::ToAbsentOnce
            | Change::ToListedApiPending
            | Change::ToGaveUp
            | Change::CountCancelSent
            | Change::UncountUnsentCancel
            | Change::UncountCancel
            | Change::MarkReading
            | Change::UnmarkReading
            | Change::SetReason(_)
            | Change::MarkNotFound
            | Change::MarkTransmitted
            | Change::CancelsAtLeastOne => {
                let Subject::Order(order_id) = subject else {
                    return;
                };
                let restarted = self.restarted(now);
                let base = self.read_base(now);

                if let Some(entry) = self.entries.get_mut(&order_id) {
                    change_entry(entry, change, restarted, base, now);
                }
            }
        }
    }

    // The phase of reads that start from the read base with a new limit
    fn restarted(&self, now: tokio::time::Instant) -> Phase {
        self.read_base(now).map_or(Phase::AwaitingRestore, |base| {
            Phase::AwaitingRead(Reads::new(base))
        })
    }

    fn act(
        &self,
        row: &Transition,
        action: Do,
        on: On,
        subject: Subject,
        case: &Case<'_>,
    ) -> Action {
        let order_id = match subject {
            Subject::Order(order_id) => order_id,
            Subject::Link | Subject::Reads => 0,
        };
        let client_order_id = case
            .client_order_id
            .map_or_else(String::new, |client_order_id| client_order_id.to_string());

        match action {
            Do::ReadOrderLists => {
                let mut reading: Vec<_> = self
                    .entries
                    .iter()
                    .filter(|(_, entry)| entry.reads().is_some_and(|reads| reads.reading))
                    .map(|(order_id, _)| *order_id)
                    .collect();
                reading.sort_unstable();
                Action::Request(Request::ReadOrderLists(reading))
            }
            Do::SendCancel => Action::Request(Request::SendCancel(order_id)),
            Do::CancelNow => Action::Request(Request::CancelNow(order_id)),
            Do::RunPresenceCheck => Action::Effect(Effect::RunPresenceCheck(order_id)),
            Do::Reject(why) => Action::Effect(Effect::EmitRejected {
                order_id,
                reason: rejection(why, case),
            }),
            Do::EmitCanceled => Action::Effect(Effect::EmitCanceled {
                order_id,
                perm_id: match case.listing {
                    Some(Listing::Listed { perm_id, .. }) => *perm_id,
                    Some(Listing::Absent | Listing::Ambiguous) | None => 0,
                },
            }),
            Do::EmitAcceptedThenCanceled => {
                Action::Effect(Effect::EmitAcceptedThenCanceled(order_id))
            }
            Do::EmitCancelRejected => Action::Effect(Effect::EmitCancelRejected {
                order_id,
                reason: case.message.unwrap_or_default().to_string(),
            }),
            Do::MarkCleanupCancel => Action::Effect(Effect::MarkCleanupCancel(order_id)),
            Do::ClearCleanupMark => Action::Effect(Effect::ClearCleanupMark(order_id)),
            Do::Info(say) => {
                Action::Log(Log::Info(self.say(say, order_id, &client_order_id, case)))
            }
            Do::Warn(say) => {
                Action::Log(Log::Warn(self.say(say, order_id, &client_order_id, case)))
            }
            Do::Error(say) => {
                Action::Log(Log::Error(self.say(say, order_id, &client_order_id, case)))
            }
            Do::SpecGap => self.gap(Some(row), on, subject, case),
        }
    }

    fn say(&self, say: Say, order_id: i32, client_order_id: &str, case: &Case<'_>) -> String {
        let order = format!("{client_order_id} (IB order ID {order_id})");
        let listing = match case.listing {
            Some(Listing::Listed {
                status: OrderStatusKind::ApiPending,
                ..
            }) => "lists it ApiPending, not yet created",
            Some(listing @ Listing::Listed { .. })
                if ListedIs::of(listing, case.facts) == ListedIs::Unsettled =>
            {
                "lists it, without showing it working"
            }
            Some(Listing::Listed { filled, .. }) if *filled > 0.0 => {
                "lists it working, filled in part; its fills arrive through the update stream"
            }
            Some(Listing::Listed { .. }) => "lists it working",
            Some(Listing::Ambiguous) => "lists it only ambiguously",
            Some(Listing::Absent) | None => "lists it nowhere, as it does a held order",
        };
        let cancels = match case.entry.map(|entry| entry.kind) {
            Some(Kind::Linked { cancels, .. }) => cancels,
            Some(Kind::Unconfirmed(_)) | None => 0,
        };

        match say {
            Say::LinkChanged => format!(
                "TWS's link to IB is {}, was {}",
                link_words(case.link_in.unwrap_or(case.link), case.now),
                link_words(case.link, case.now)
            ),
            Say::LinkLostTooLong => format!(
                "TWS has reported its link to IB lost for over {} s; IB's order lists are read for these orders once it reports it restored: {}",
                LINK_LOST_WARNING.as_secs(),
                self.names(|entry| entry.phase == Phase::AwaitingRestore)
            ),
            Say::ReadsFailing => format!(
                "Could not read IB's order lists for {}: {}; reads are retried up to {} s apart without another warning until one succeeds",
                self.names(|entry| entry.reads().is_some_and(|reads| reads.reading)),
                case.message.unwrap_or_default(),
                READ_RETRY_DELAY_MAX.as_secs()
            ),
            Say::Cancelling => {
                format!("Cancelling order {order} of a linked list sent in part: IB {listing}")
            }
            Say::FilledUnconfirmed => format!(
                "Order {order} filled at IB after TWS named it pending creation or answered its cancel with 10147; its fills arrive through the update stream"
            ),
            Say::FilledLinked => format!(
                "Order {order} filled at IB although its linked orders were rejected unsent; its fills arrive through the update stream"
            ),
            Say::HandedOver => {
                let miss = match case.cleanup_miss {
                    Some(CleanupMissCause::SendFailed) => "failed to send",
                    Some(CleanupMissCause::TimedOut) | None => "was not sent in time",
                };
                format!(
                    "Order {order} can be working or held at IB without its linked orders: its cleanup cancel {miss}; it is cancelled once IB's order lists can be read"
                )
            }
            Say::GaveUp => format!(
                "Gave up checking IB order {order}: its next read would fall more than {} s after its check began; it is left as it is until the link changes, a 1104 names it, or TWS answers a strategy cancel of it with 10147",
                READ_LIMIT.as_secs()
            ),
            Say::GaveUpApiPending => format!(
                "Gave up checking IB order {order}: TWS still lists it ApiPending, not yet created, and its next read would fall more than {} s after its check began; it is left as it is until the link changes, a 1104 names it, or TWS answers a strategy cancel of it with 10147",
                READ_LIMIT.as_secs()
            ),
            Say::Exhausted => format!(
                "Order {order} of a linked list sent in part stays unresolved after {cancels} cancels: IB {listing}; resolve it at IB"
            ),
            Say::ReportedNotFound => format!(
                "Order {order} of a linked list sent in part was reported by IB, yet TWS answered its cancel with 10147 and IB lists it nowhere; its venue state needs reconciliation"
            ),
        }
    }

    // A spec gap for a subject no row matches, or that a row names as one
    fn gap(&self, row: Option<&Transition>, on: On, subject: Subject, case: &Case<'_>) -> Action {
        let state = match subject {
            Subject::Link => format!("link {:?}, warned {}", self.link, self.link_warned),
            Subject::Reads => format!(
                "reads in flight {}, delayed until {:?}, failing {}",
                self.read_in_flight, self.not_before, self.reads_failing
            ),
            Subject::Order(order_id) => {
                format!("order {order_id} {:?}, link {:?}", case.entry, self.link)
            }
        };
        let row = row.map_or_else(
            || "no row matches".to_string(),
            |row| format!("row {} ({:?})", row.name, row.evidence),
        );
        let link_in = case
            .link_in
            .map_or_else(String::new, |link| format!(", link {link:?}"));
        Action::Log(Log::SpecGap {
            state,
            event: format!(
                "{on:?}{link_in}, facts {:?}, report {:?}, reply {:?}, listing {:?}; {row}",
                case.facts, case.report, case.reply, case.listing
            ),
        })
    }

    fn names(&self, filter: impl Fn(&Entry) -> bool) -> String {
        let mut names: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, entry)| filter(entry))
            .map(|(order_id, entry)| format!("{} (IB order ID {order_id})", entry.client_order_id))
            .collect();
        names.sort();
        names.join(", ")
    }
}

// Applies a change to an order's entry: `restarted` is the phase of reads that start over and
// `base` the read base
fn change_entry(
    entry: &mut Entry,
    change: Change,
    restarted: Phase,
    base: Option<tokio::time::Instant>,
    now: tokio::time::Instant,
) {
    let reads = entry.reads();
    let limit_base = reads.map_or(now, |reads| reads.limit_base);

    match change {
        Change::StartReads => entry.phase = restarted,
        Change::ToAwaitingRestore => entry.phase = Phase::AwaitingRestore,
        Change::StartReadsKeepingLimit => {
            entry.phase = match (base, reads) {
                (Some(base), Some(reads)) => Phase::AwaitingRead(reads.moved_to(base)),
                (None, _) | (Some(_), None) => restarted,
            };
        }
        Change::ToListedApiPending => {
            entry.phase = match (base, reads) {
                (Some(base), Some(reads)) => Phase::ListedApiPending(reads.moved_to(base)),
                (Some(base), None) => Phase::ListedApiPending(Reads::new(base)),
                (None, _) => Phase::AwaitingRestore,
            };
        }
        Change::ToAbsentOnce => {
            if let Some(reads) = reads {
                entry.phase = Phase::AbsentOnce(Reads {
                    reading: false,
                    ..reads
                });
            }
        }
        Change::ToGaveUp => entry.phase = Phase::GaveUp,
        Change::CountCancelSent => {
            entry.phase = Phase::CancelSent(Reads {
                base: now,
                limit_base,
                reading: false,
            });

            if let Kind::Linked { cancels, .. } = &mut entry.kind {
                *cancels += 1;
            }
        }
        Change::UncountUnsentCancel => {
            if let Phase::CancelSent(reads) = entry.phase {
                entry.phase = Phase::AwaitingRead(reads);
            }

            if let Kind::Linked { cancels, .. } = &mut entry.kind {
                *cancels = cancels.saturating_sub(1);
            }
        }
        Change::UncountCancel => {
            if let Kind::Linked { cancels, .. } = &mut entry.kind {
                *cancels = cancels.saturating_sub(1);
            }
        }
        Change::MarkReading | Change::UnmarkReading => {
            if let Some(reads) = entry.reads_mut() {
                reads.reading = change == Change::MarkReading;
            }
        }
        Change::SetReason(new) => {
            if let Kind::Unconfirmed(reason) = &mut entry.kind {
                *reason = new;
            }
        }
        Change::MarkNotFound => {
            if let Kind::Linked { not_found, .. } = &mut entry.kind {
                *not_found = true;
            }
        }
        Change::MarkTransmitted => {
            if let Kind::Linked { transmitted, .. } = &mut entry.kind {
                *transmitted = true;
            }
        }
        Change::CancelsAtLeastOne => {
            if let Kind::Linked { cancels, .. } = &mut entry.kind {
                *cancels = (*cancels).max(1);
            }
        }
        Change::TakeLink
        | Change::LinkWarned
        | Change::RestartOrders
        | Change::ReadStarted
        | Change::ReadDone
        | Change::ReadsDelayed
        | Change::ReadsCleared
        | Change::ReadsFailing
        | Change::Forget
        | Change::Enter(_) => {}
    }
}

// The link as the log names it at `now`
fn link_words(link: Link, now: tokio::time::Instant) -> String {
    let lasted = |since| {
        now.saturating_duration_since(tokio::time::Instant::from_std(since))
            .as_secs()
    };
    let tws = match link.tws {
        Tws::Up => "up".to_string(),
        Tws::Lost { since } => format!("lost for {} s", lasted(since)),
        Tws::Unknown { since } => format!("unknown for {} s", lasted(since)),
        Tws::Unmodeled => "in a state ibapi added".to_string(),
    };
    format!(
        "{tws} (transport session {}, epoch {})",
        link.session, link.epoch
    )
}

fn rejection(why: Why, case: &Case<'_>) -> String {
    match why {
        Why::EntryReason => match case.entry.map(|entry| entry.kind) {
            Some(Kind::Unconfirmed(reason)) => reason.rejection().to_string(),
            Some(Kind::Linked { .. }) | None => LINKED_NOT_FOUND_REJECTION.to_string(),
        },
        Why::HeldDiscarded => LINKED_HELD_DISCARDED_REJECTION.to_string(),
        Why::LinkedNotFound => LINKED_NOT_FOUND_REJECTION.to_string(),
        Why::Listed => match case.listing.and_then(listed_outcome) {
            Some(ListedOutcome::Rejected(reason)) => reason.to_string(),
            Some(ListedOutcome::Canceled | ListedOutcome::Filled | ListedOutcome::Open) | None => {
                parse::INACTIVE_REJECTION.to_string()
            }
        },
    }
}

#[cfg(test)]
mod tests;
