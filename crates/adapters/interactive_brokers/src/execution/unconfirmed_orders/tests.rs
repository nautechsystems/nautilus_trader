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

use rstest::rstest;

use super::{super::order_meaning::Hold, *};

// One step of a sequence: the event at `at` seconds, the actions it returns, the state after it
// (see `summary`), and the next wake-up in seconds
struct Step {
    at: u64,
    event: Event,
    actions: Vec<Action>,
    state: &'static str,
    wake: Option<u64>,
}

fn step(
    at: u64,
    event: Event,
    actions: Vec<Action>,
    state: &'static str,
    wake: Option<u64>,
) -> Step {
    Step {
        at,
        event,
        actions,
        state,
        wake,
    }
}

fn id(order_id: i32) -> (i32, ClientOrderId) {
    (
        order_id,
        ClientOrderId::from(format!("O-{order_id}").as_str()),
    )
}

// ibapi's link state: up, or lost or unknown since `since` seconds from `start`, with the
// transport session and epoch
fn link_up(session: u64, epoch: u64) -> Link {
    Link {
        tws: Tws::Up,
        session,
        epoch,
    }
}

fn link_lost(start: tokio::time::Instant, since: u64, session: u64, epoch: u64) -> Link {
    Link {
        tws: Tws::Lost {
            since: (start + Duration::from_secs(since)).into_std(),
        },
        session,
        epoch,
    }
}

fn link_unknown(start: tokio::time::Instant, since: u64, session: u64, epoch: u64) -> Link {
    Link {
        tws: Tws::Unknown {
            since: (start + Duration::from_secs(since)).into_std(),
        },
        session,
        epoch,
    }
}

// ibapi's link state in a state a later ibapi adds, with the transport session and epoch
fn link_unmodeled(session: u64, epoch: u64) -> Link {
    Link {
        tws: Tws::Unmodeled,
        session,
        epoch,
    }
}

// The info a link change logs. Each link is written `<state> <session>.<epoch>`, the state `up`,
// or `lost` or `unknown` with the seconds it has lasted
fn link_changed(was: &str, is: &str) -> Action {
    let words = |link: &str| {
        let (state, counters) = link.rsplit_once(' ').unwrap();
        let (session, epoch) = counters.split_once('.').unwrap();
        let state = match state.split_once(' ') {
            Some((state, secs)) => format!("{state} for {secs} s"),
            None => state.to_string(),
        };
        format!("{state} (transport session {session}, epoch {epoch})")
    };
    Action::Log(Log::Info(format!(
        "TWS's link to IB is {}, was {}",
        words(is),
        words(was)
    )))
}

fn named(order_ids: &[i32]) -> Event {
    Event::NamedPending(order_ids.iter().map(|&order_id| id(order_id)).collect())
}

fn timed_out(order_ids: &[i32]) -> Event {
    Event::LinkedCleanupMissed(
        order_ids
            .iter()
            .map(|&order_id| CleanupMiss {
                order_id,
                client_order_id: id(order_id).1,
                facts: OrderFacts::default(),
                cause: CleanupMissCause::TimedOut,
            })
            .collect(),
    )
}

fn cleanup_pending() -> OrderFacts {
    OrderFacts {
        cleanup_cancel_pending: true,
        ..OrderFacts::default()
    }
}

fn locate_held() -> OrderFacts {
    OrderFacts {
        locate_held: true,
        ..OrderFacts::default()
    }
}

fn strategy_pending() -> OrderFacts {
    OrderFacts {
        strategy_cancel_pending: true,
        ..OrderFacts::default()
    }
}

// TWS's refusal of a cancel with the notice `code`, as TWS words it (the 10148 of a filled order),
// whose cancel reply ibapi reads; the message names the code
fn refused(order_id: i32, code: i32, facts: OrderFacts) -> Event {
    let text = match code {
        10147 => format!("OrderId {order_id} that needs to be cancelled is not found."),
        10148 => format!(
            "OrderId {order_id} that needs to be cancelled cannot be cancelled, state: Filled."
        ),
        161 => "Cancel attempted when order is not in a cancellable state.".to_string(),
        _ => "No security definition has been found for the request".to_string(),
    };
    let notice = Notice {
        request_id: Some(order_id),
        code,
        message: text,
        error_time: None,
        advanced_order_reject_json: None,
    };
    Event::CancelRefused {
        order_id,
        client_order_id: id(order_id).1,
        reply: ReplyIs::of(notice.cancel_reply().as_ref()),
        message: format!("refused {code}"),
        facts,
    }
}

// A cancel reply a later ibapi adds, which the notice handler feeds as a refusal
fn refused_unmodeled(order_id: i32, facts: OrderFacts) -> Event {
    Event::CancelRefused {
        order_id,
        client_order_id: id(order_id).1,
        reply: ReplyIs::Unmodeled,
        message: "a reply ibapi added".to_string(),
        facts,
    }
}

// TWS answered the cleanup cancel (`cleanup`) or the strategy's cancel with 10147
fn not_found(order_id: i32, cleanup: bool) -> Event {
    let facts = if cleanup {
        cleanup_pending()
    } else {
        strategy_pending()
    };
    refused(order_id, 10147, facts)
}

fn cancel_rejected(order_id: i32) -> Action {
    Action::Effect(Effect::EmitCancelRejected {
        order_id,
        reason: "refused 10147".to_string(),
    })
}

fn seen(order_id: i32, status: OrderStatusKind) -> Event {
    Event::OrderReported {
        order_id,
        report: Report::Status(status),
    }
}

fn confirmed(order_id: i32, accepted: bool, cleanup_cancel_pending: bool) -> Event {
    Event::CancelConfirmed {
        order_id,
        facts: OrderFacts {
            accepted,
            cleanup_cancel_pending,
            ..OrderFacts::default()
        },
    }
}

fn accepted_then_canceled(order_id: i32) -> Action {
    Action::Effect(Effect::EmitAcceptedThenCanceled(order_id))
}

fn read(listings: &[(i32, Listing)]) -> Event {
    read_with(listings, false)
}

fn read_with(listings: &[(i32, Listing)], strategy_cancel_pending: bool) -> Event {
    Event::ListsRead(
        listings
            .iter()
            .map(|(order_id, listing)| OrderRead {
                order_id: *order_id,
                listing: listing.clone(),
                facts: OrderFacts {
                    strategy_cancel_pending,
                    ..OrderFacts::default()
                },
            })
            .collect(),
    )
}

fn working(filled: f64) -> Listing {
    listed(OrderStatusKind::Submitted, filled)
}

fn finished(status: OrderStatusKind) -> Listing {
    listed(status, 0.0)
}

// An open row of a finished status, still listed, as the library reads it with no context
fn open_finished(status: OrderStatusKind, filled: f64) -> Listing {
    listed_as(status, filled, "", OrderMeaning::Unsettled)
}

// A row of a plain order: the meaning `order_meaning` gives it, which an open row of a working
// status reads as working, and a row of a finished status reads as a completed row it leaves
// finished
fn listed(status: OrderStatusKind, filled: f64) -> Listing {
    let meaning = match &status {
        OrderStatusKind::Unknown(_) => OrderMeaning::Unmodeled,
        OrderStatusKind::ApiPending => OrderMeaning::Unsettled,
        OrderStatusKind::PendingSubmit
        | OrderStatusKind::PreSubmitted
        | OrderStatusKind::Submitted => OrderMeaning::Working { hold: None },
        OrderStatusKind::PendingCancel => OrderMeaning::CancelInFlight,
        OrderStatusKind::Filled
        | OrderStatusKind::Cancelled
        | OrderStatusKind::ApiCancelled
        | OrderStatusKind::Inactive => OrderMeaning::Finished,
    };
    listed_as(status, filled, "", meaning)
}

fn listed_as(
    status: OrderStatusKind,
    filled: f64,
    completed_status: &str,
    meaning: OrderMeaning,
) -> Listing {
    Listing::Listed {
        status,
        perm_id: 9_055,
        filled,
        completed_status: completed_status.to_string(),
        meaning,
    }
}

fn reads(order_ids: &[i32]) -> Action {
    Action::Request(Request::ReadOrderLists(order_ids.to_vec()))
}

fn reject(order_id: i32, reason: &str) -> Action {
    Action::Effect(Effect::EmitRejected {
        order_id,
        reason: reason.to_string(),
    })
}

fn warn(text: &str) -> Action {
    Action::Log(Log::Warn(text.to_string()))
}

fn error(text: &str) -> Action {
    Action::Log(Log::Error(text.to_string()))
}

fn read_failed() -> Event {
    Event::ReadFailed("timed out".to_string())
}

// The warning of the first of a run of failed reads, which judged `names`
fn reads_failing(names: &str) -> Action {
    warn(&format!(
        "Could not read IB's order lists for {names}: timed out; reads are retried up to 30 s apart without another warning until one succeeds"
    ))
}

fn cancelling(order_id: i32, listing: &str) -> Vec<Action> {
    vec![
        warn(&format!(
            "Cancelling order O-{order_id} (IB order ID {order_id}) of a linked list sent in part: IB {listing}"
        )),
        Action::Effect(Effect::MarkCleanupCancel(order_id)),
        Action::Request(Request::SendCancel(order_id)),
    ]
}

fn timed_out_error(order_id: i32) -> Action {
    error(&format!(
        "Order O-{order_id} (IB order ID {order_id}) can be working or held at IB without its linked orders: its cleanup cancel was not sent in time; it is cancelled once IB's order lists can be read"
    ))
}

// The link and each order's kind and phase, with times in seconds from the start: `Up`,
// `Lost(<since>)` (`,warned` once the waiting orders were logged), `Unknown(<since>)`, or
// `Unmodeled`, then
// `#<session>.<epoch>` unless both are 0;
// `U:named`/`U:10147` for an unconfirmed order, `L<cancels>` (`nf` after a 10147, `t` once IB
// listed it working or reported on it) for one of a linked list sent in part; `read@<base>`,
// `absent1@<base>`, `sent@<base>`, `api@<base>` (listed ApiPending), with `/<limit base>` when it
// differs and `*` while a read judges it
fn summary(machine: &UnconfirmedOrders, start: tokio::time::Instant) -> String {
    let secs = |at: tokio::time::Instant| at.duration_since(start).as_secs();
    let link = match machine.link.tws {
        Tws::Up => "Up".to_string(),
        Tws::Lost { since } => format!(
            "Lost({}{})",
            secs(tokio::time::Instant::from_std(since)),
            if machine.link_warned { ",warned" } else { "" }
        ),
        Tws::Unknown { since } => {
            format!("Unknown({})", secs(tokio::time::Instant::from_std(since)))
        }
        Tws::Unmodeled => "Unmodeled".to_string(),
    };
    let link = match (machine.link.session, machine.link.epoch) {
        (0, 0) => link,
        (session, epoch) => format!("{link}#{session}.{epoch}"),
    };
    let reads = |name: &str, reads: &Reads| {
        let limit = if reads.limit_base == reads.base {
            String::new()
        } else {
            format!("/{}", secs(reads.limit_base))
        };
        let reading = if reads.reading { "*" } else { "" };
        format!("{name}@{}{limit}{reading}", secs(reads.base))
    };
    let mut entries: Vec<_> = machine.entries.iter().collect();
    entries.sort_by_key(|(order_id, _)| **order_id);
    let entries: Vec<_> = entries
        .into_iter()
        .map(|(order_id, entry)| {
            let kind = match entry.kind {
                Kind::Unconfirmed(UnconfirmedReason::NamedPending) => "U:named".to_string(),
                Kind::Unconfirmed(UnconfirmedReason::CancelNotFound) => "U:10147".to_string(),
                Kind::Linked {
                    cancels,
                    not_found,
                    transmitted,
                } => format!(
                    "L{cancels}{}{}",
                    if not_found { "nf" } else { "" },
                    if transmitted { "t" } else { "" }
                ),
            };
            let phase = match &entry.phase {
                Phase::AwaitingRestore => "restore".to_string(),
                Phase::AwaitingRead(r) => reads("read", r),
                Phase::AbsentOnce(r) => reads("absent1", r),
                Phase::CancelSent(r) => reads("sent", r),
                Phase::ListedApiPending(r) => reads("api", r),
                Phase::GaveUp => "gaveup".to_string(),
            };
            format!("{order_id}:{kind}/{phase}")
        })
        .collect();

    if entries.is_empty() {
        link
    } else {
        format!("{link} {}", entries.join(" "))
    }
}

fn run(
    start_link: fn(tokio::time::Instant) -> Link,
    steps: Vec<Step>,
    start: tokio::time::Instant,
) {
    let mut machine = UnconfirmedOrders {
        link: start_link(start),
        ..UnconfirmedOrders::default()
    };

    for (
        index,
        Step {
            at,
            event,
            actions,
            state,
            wake,
        },
    ) in steps.into_iter().enumerate()
    {
        let label = format!("step {index} at {at} s: {event:?}");
        let returned = machine.step(event, start + Duration::from_secs(at));
        assert_eq!(returned, actions, "actions of {label}");
        assert_eq!(summary(&machine, start), state, "state after {label}");
        assert_eq!(
            machine
                .next_wake()
                .map(|at| at.duration_since(start).as_secs()),
            wake,
            "wake-up after {label}"
        );
        assert_wakes_for_the_first_tick_that_acts(&machine, start, &|| label.clone());
    }
}

fn start_up(_start: tokio::time::Instant) -> Link {
    link_up(0, 0)
}

fn start_unknown(start: tokio::time::Instant) -> Link {
    link_unknown(start, 0, 0, 0)
}

fn start_lost(start: tokio::time::Instant) -> Link {
    link_lost(start, 0, 0, 0)
}

// Reads count 5 s and 30 s from the mark while the link is up, and two absent reads reject
fn named_absent_twice(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(0, named(&[55]), vec![], "Up 55:U:named/read@0", Some(5)),
        step(4, Event::Tick, vec![], "Up 55:U:named/read@0", Some(5)),
        step(
            5,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/read@0*",
            None,
        ),
        step(
            5,
            read(&[(55, Listing::Absent)]),
            vec![],
            "Up 55:U:named/absent1@0",
            Some(30),
        ),
        step(
            30,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/absent1@0*",
            None,
        ),
        step(
            30,
            read(&[(55, Listing::Absent)]),
            vec![reject(55, PENDING_CREATION_REJECTION)],
            "Up",
            None,
        ),
    ]
}

// A 1104 names an order IB lists Inactive, and the order is rejected, unless its last status
// held it for a short-sale locate: then it is working at IB, and left alone and forgotten
fn named_listed_inactive(facts: OrderFacts, outcome: Vec<Action>) -> Vec<Step> {
    vec![
        step(0, named(&[55]), vec![], "Up 55:U:named/read@0", Some(5)),
        step(
            5,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/read@0*",
            None,
        ),
        step(
            5,
            read_facts(55, finished(OrderStatusKind::Inactive), facts),
            outcome,
            "Up",
            None,
        ),
    ]
}

fn named_inactive_rejected(_start: tokio::time::Instant) -> Vec<Step> {
    named_listed_inactive(
        OrderFacts::default(),
        vec![reject(55, "IB reports Inactive after a venue notice")],
    )
}

fn named_inactive_locate_held(_start: tokio::time::Instant) -> Vec<Step> {
    named_listed_inactive(locate_held(), vec![])
}

// A linked order IB holds for a short-sale locate lists Inactive, which counts as working, so it
// is cancelled again after each re-read, as a working order is
fn linked_locate_held(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            timed_out(&[55]),
            vec![timed_out_error(55)],
            "Up 55:L0/read@0",
            Some(5),
        ),
        step(5, Event::Tick, vec![reads(&[55])], "Up 55:L0/read@0*", None),
        step(
            5,
            read_facts(55, finished(OrderStatusKind::Inactive), locate_held()),
            cancelling(55, "lists it working"),
            "Up 55:L1t/sent@5/0",
            Some(10),
        ),
        step(
            10,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:L1t/sent@5/0*",
            None,
        ),
        step(
            10,
            read_facts(55, finished(OrderStatusKind::Inactive), locate_held()),
            cancelling(55, "lists it working"),
            "Up 55:L2t/sent@10/0",
            Some(15),
        ),
    ]
}

// An order IB lists, or reports on, is left alone and forgotten
fn named_listed(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            named(&[55, 57]),
            vec![],
            "Up 55:U:named/read@0 57:U:named/read@0",
            Some(5),
        ),
        step(
            1,
            seen(57, OrderStatusKind::Submitted),
            vec![],
            "Up 55:U:named/read@0",
            Some(5),
        ),
        step(
            5,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/read@0*",
            None,
        ),
        step(5, read(&[(55, working(0.0))]), vec![], "Up", None),
    ]
}

// TWS reports ApiPending for an order it may never create, so that status leaves an order 1104
// named in the machine, whichever of the two the session applies first
fn named_then_api_pending(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(0, named(&[55]), vec![], "Up 55:U:named/read@0", Some(5)),
        step(
            1,
            seen(55, OrderStatusKind::ApiPending),
            vec![],
            "Up 55:U:named/read@0",
            Some(5),
        ),
        step(
            5,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/read@0*",
            None,
        ),
        step(
            5,
            read(&[(55, Listing::Absent)]),
            vec![],
            "Up 55:U:named/absent1@0",
            Some(30),
        ),
        step(
            30,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/absent1@0*",
            None,
        ),
        step(
            30,
            read(&[(55, Listing::Absent)]),
            vec![reject(55, PENDING_CREATION_REJECTION)],
            "Up",
            None,
        ),
    ]
}

// A 1100 discards the read in flight; the reads wait for the restore and count from it
fn lost_during_read(start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(0, named(&[55]), vec![], "Up 55:U:named/read@0", Some(5)),
        step(
            5,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/read@0*",
            None,
        ),
        step(
            6,
            Event::Link(link_lost(start, 6, 0, 0)),
            vec![link_changed("up 0.0", "lost 0 0.0")],
            "Lost(6) 55:U:named/restore",
            Some(606),
        ),
        step(
            6,
            read(&[(55, Listing::Absent)]),
            vec![],
            "Lost(6) 55:U:named/restore",
            Some(606),
        ),
        step(
            20,
            Event::Link(link_up(0, 1)),
            vec![link_changed("lost 14 0.0", "up 0.1")],
            "Up#0.1 55:U:named/read@20",
            Some(25),
        ),
    ]
}

// Order 55 is read once, the link drops again, 1104 names order 57, and both are read 5 s and
// 30 s after the second restore
fn second_outage(start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            named(&[55]),
            vec![],
            "Lost(0) 55:U:named/restore",
            Some(600),
        ),
        step(
            0,
            Event::Link(link_up(0, 1)),
            vec![link_changed("lost 0 0.0", "up 0.1")],
            "Up#0.1 55:U:named/read@0",
            Some(5),
        ),
        step(
            5,
            Event::Tick,
            vec![reads(&[55])],
            "Up#0.1 55:U:named/read@0*",
            None,
        ),
        step(
            5,
            read(&[(55, Listing::Absent)]),
            vec![],
            "Up#0.1 55:U:named/absent1@0",
            Some(30),
        ),
        step(
            10,
            Event::Link(link_lost(start, 10, 0, 1)),
            vec![link_changed("up 0.1", "lost 0 0.1")],
            "Lost(10)#0.1 55:U:named/restore",
            Some(610),
        ),
        step(
            12,
            named(&[57]),
            vec![],
            "Lost(10)#0.1 55:U:named/restore 57:U:named/restore",
            Some(610),
        ),
        step(
            20,
            Event::Link(link_up(0, 2)),
            vec![link_changed("lost 10 0.1", "up 0.2")],
            "Up#0.2 55:U:named/read@20 57:U:named/read@20",
            Some(25),
        ),
        step(
            25,
            Event::Tick,
            vec![reads(&[55, 57])],
            "Up#0.2 55:U:named/read@20* 57:U:named/read@20*",
            None,
        ),
        step(
            25,
            read(&[(55, Listing::Absent), (57, Listing::Absent)]),
            vec![],
            "Up#0.2 55:U:named/absent1@20 57:U:named/absent1@20",
            Some(50),
        ),
        step(
            50,
            Event::Tick,
            vec![reads(&[55, 57])],
            "Up#0.2 55:U:named/absent1@20* 57:U:named/absent1@20*",
            None,
        ),
        step(
            50,
            read(&[(55, Listing::Absent), (57, Listing::Absent)]),
            vec![
                reject(55, PENDING_CREATION_REJECTION),
                reject(57, PENDING_CREATION_REJECTION),
            ],
            "Up#0.2",
            None,
        ),
    ]
}

// TWS creates order 57 on restore: the first read after it lists the order, which is left alone
fn created_on_restore(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            11,
            named(&[57]),
            vec![],
            "Lost(0) 57:U:named/restore",
            Some(600),
        ),
        step(
            45,
            Event::Link(link_up(0, 1)),
            vec![link_changed("lost 45 0.0", "up 0.1")],
            "Up#0.1 57:U:named/read@45",
            Some(50),
        ),
        step(
            50,
            Event::Tick,
            vec![reads(&[57])],
            "Up#0.1 57:U:named/read@45*",
            None,
        ),
        step(50, read(&[(57, working(0.0))]), vec![], "Up#0.1", None),
    ]
}

// A 1104 that names the order again after the restore restarts its reads from now, within the
// limit that runs from the restore
fn renamed_after_restore(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(0, named(&[55]), vec![], "Up 55:U:named/read@0", Some(5)),
        step(
            5,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/read@0*",
            None,
        ),
        step(
            5,
            read(&[(55, Listing::Absent)]),
            vec![],
            "Up 55:U:named/absent1@0",
            Some(30),
        ),
        step(
            10,
            named(&[55]),
            vec![],
            "Up 55:U:named/read@10/0",
            Some(15),
        ),
        step(
            15,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/read@10/0*",
            None,
        ),
        step(
            15,
            read(&[(55, Listing::Absent)]),
            vec![],
            "Up 55:U:named/absent1@10/0",
            Some(40),
        ),
        step(
            40,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/absent1@10/0*",
            None,
        ),
        step(
            40,
            read(&[(55, Listing::Absent)]),
            vec![reject(55, PENDING_CREATION_REJECTION)],
            "Up",
            None,
        ),
    ]
}

// A cancel answered with 10147 during an outage waits for the restore
fn cancel_not_found_during_outage(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            1,
            not_found(55, false),
            vec![cancel_rejected(55)],
            "Lost(0) 55:U:10147/restore",
            Some(600),
        ),
        step(
            60,
            Event::Link(link_up(0, 1)),
            vec![link_changed("lost 60 0.0", "up 0.1")],
            "Up#0.1 55:U:10147/read@60",
            Some(65),
        ),
        step(
            65,
            Event::Tick,
            vec![reads(&[55])],
            "Up#0.1 55:U:10147/read@60*",
            None,
        ),
        step(
            65,
            read(&[(55, Listing::Absent)]),
            vec![],
            "Up#0.1 55:U:10147/absent1@60",
            Some(90),
        ),
        step(
            90,
            Event::Tick,
            vec![reads(&[55])],
            "Up#0.1 55:U:10147/absent1@60*",
            None,
        ),
        step(
            90,
            read(&[(55, Listing::Absent)]),
            vec![reject(55, CANCEL_NOT_FOUND_REJECTION)],
            "Up#0.1",
            None,
        ),
    ]
}

// A transport reconnect makes ibapi's link state unknown since the new session began; the reads
// count from 30 s later, and with no 1100 the link stays unknown and the reads go on
fn reconnect_without_loss(start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(0, named(&[55]), vec![], "Up 55:U:named/read@0", Some(5)),
        step(
            2,
            Event::Link(link_unknown(start, 2, 1, 0)),
            vec![link_changed("up 0.0", "unknown 0 1.0")],
            "Unknown(2)#1.0 55:U:named/read@32",
            Some(37),
        ),
        step(
            37,
            Event::Tick,
            vec![reads(&[55])],
            "Unknown(2)#1.0 55:U:named/read@32*",
            None,
        ),
    ]
}

// A 1100 after a transport reconnect makes the reads wait for the restore
fn reconnect_then_loss(start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(0, named(&[55]), vec![], "Up 55:U:named/read@0", Some(5)),
        step(
            2,
            Event::Link(link_unknown(start, 2, 1, 0)),
            vec![link_changed("up 0.0", "unknown 0 1.0")],
            "Unknown(2)#1.0 55:U:named/read@32",
            Some(37),
        ),
        step(
            5,
            Event::Link(link_lost(start, 5, 1, 0)),
            vec![link_changed("unknown 3 1.0", "lost 0 1.0")],
            "Lost(5)#1.0 55:U:named/restore",
            Some(605),
        ),
        step(
            40,
            Event::Link(link_up(1, 1)),
            vec![link_changed("lost 35 1.0", "up 1.1")],
            "Up#1.1 55:U:named/read@40",
            Some(45),
        ),
    ]
}

// A 1100 in the reconnect's handshake reaches ibapi's link state before ibapi's reconnect gap,
// which then finds the new session's link lost and changes nothing
fn reconnect_keeps_loss(start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            named(&[55]),
            vec![],
            "Lost(0) 55:U:named/restore",
            Some(600),
        ),
        step(
            2,
            Event::Link(link_lost(start, 2, 1, 0)),
            vec![link_changed("lost 2 0.0", "lost 0 1.0")],
            "Lost(2)#1.0 55:U:named/restore",
            Some(602),
        ),
        step(
            2,
            Event::Link(link_lost(start, 2, 1, 0)),
            vec![],
            "Lost(2)#1.0 55:U:named/restore",
            Some(602),
        ),
        step(
            50,
            Event::Link(link_up(1, 1)),
            vec![link_changed("lost 48 1.0", "up 1.1")],
            "Up#1.1 55:U:named/read@50",
            Some(55),
        ),
    ]
}

// A link lost when the session ended in process stays lost through the next session's start,
// and that session's link state, unknown since it began, then starts the reads of either
// session's marks 30 s later
fn lost_then_connected(start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            named(&[55]),
            vec![],
            "Lost(0) 55:U:named/restore",
            Some(600),
        ),
        step(
            50,
            Event::Connected,
            vec![],
            "Lost(0) 55:U:named/restore",
            Some(600),
        ),
        step(
            50,
            Event::Link(link_unknown(start, 50, 0, 0)),
            vec![link_changed("lost 50 0.0", "unknown 0 0.0")],
            "Unknown(50) 55:U:named/read@80",
            Some(85),
        ),
        step(
            60,
            named(&[57]),
            vec![],
            "Unknown(50) 55:U:named/read@80 57:U:named/read@80",
            Some(85),
        ),
        step(
            85,
            Event::Tick,
            vec![reads(&[55, 57])],
            "Unknown(50) 55:U:named/read@80* 57:U:named/read@80*",
            None,
        ),
    ]
}

// TWS's link lost for over 10 minutes is logged with the orders that wait on it
fn lost_too_long(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            1,
            named(&[55]),
            vec![],
            "Lost(0) 55:U:named/restore",
            Some(600),
        ),
        step(
            600,
            Event::Tick,
            vec![warn(
                "TWS has reported its link to IB lost for over 600 s; IB's order lists are read for these orders once it reports it restored: O-55 (IB order ID 55)",
            )],
            "Lost(0,warned) 55:U:named/restore",
            None,
        ),
    ]
}

// A link lost for over 10 minutes with no order waiting on it is not logged then; the first order
// that starts waiting on it later is logged on the next tick, which falls due at once
fn lost_too_long_then_named(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(610, Event::Tick, vec![], "Lost(0)", None),
        step(
            620,
            named(&[55]),
            vec![],
            "Lost(0) 55:U:named/restore",
            Some(600),
        ),
        step(
            620,
            Event::Tick,
            vec![warn(
                "TWS has reported its link to IB lost for over 600 s; IB's order lists are read for these orders once it reports it restored: O-55 (IB order ID 55)",
            )],
            "Lost(0,warned) 55:U:named/restore",
            None,
        ),
    ]
}

// Ambiguous rows are read again after the retry delay, from the same base
fn ambiguous_rows(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(0, named(&[55]), vec![], "Up 55:U:named/read@0", Some(5)),
        step(
            5,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/read@0*",
            None,
        ),
        step(
            5,
            read(&[(55, Listing::Ambiguous)]),
            vec![],
            "Up 55:U:named/read@0",
            Some(6),
        ),
        step(
            6,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/read@0*",
            None,
        ),
        step(
            6,
            read_failed(),
            vec![reads_failing("O-55 (IB order ID 55)")],
            "Up 55:U:named/read@0",
            Some(8),
        ),
    ]
}

// A linked order is cancelled whatever IB's lists show: listed ApiPending, as TWS has it but has
// not created it, or matched only ambiguously
fn linked_listed_api_pending_or_ambiguous(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            timed_out(&[55]),
            vec![timed_out_error(55)],
            "Up 55:L0/read@0",
            Some(5),
        ),
        step(5, Event::Tick, vec![reads(&[55])], "Up 55:L0/read@0*", None),
        step(
            5,
            read(&[(55, listed(OrderStatusKind::ApiPending, 0.0))]),
            cancelling(55, "lists it ApiPending, not yet created"),
            "Up 55:L1/sent@5/0",
            Some(10),
        ),
        step(
            10,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:L1/sent@5/0*",
            None,
        ),
        step(
            10,
            read(&[(55, Listing::Ambiguous)]),
            cancelling(55, "lists it only ambiguously"),
            "Up 55:L2/sent@10/0",
            Some(15),
        ),
    ]
}

// A cleanup cancel that timed out, here while the link is lost, hands the order over; once reads
// succeed it is cancelled whatever the lists show, and a held order's discard rejects it
fn linked_held(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            1,
            timed_out(&[55]),
            vec![timed_out_error(55)],
            "Lost(0) 55:L0/restore",
            Some(600),
        ),
        step(
            30,
            Event::Link(link_up(0, 1)),
            vec![link_changed("lost 30 0.0", "up 0.1")],
            "Up#0.1 55:L0/read@30",
            Some(35),
        ),
        step(
            35,
            Event::Tick,
            vec![reads(&[55])],
            "Up#0.1 55:L0/read@30*",
            None,
        ),
        step(
            35,
            read(&[(55, Listing::Absent)]),
            cancelling(55, "lists it nowhere, as it does a held order"),
            "Up#0.1 55:L1/sent@35/30",
            Some(40),
        ),
        step(
            35,
            confirmed(55, false, true),
            vec![reject(55, LINKED_HELD_DISCARDED_REJECTION)],
            "Up#0.1",
            None,
        ),
    ]
}

// A working order is cancelled again after each re-read, at most three times
fn linked_stays_working(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            timed_out(&[55]),
            vec![timed_out_error(55)],
            "Up 55:L0/read@0",
            Some(5),
        ),
        step(5, Event::Tick, vec![reads(&[55])], "Up 55:L0/read@0*", None),
        step(
            5,
            read(&[(55, working(0.0))]),
            cancelling(55, "lists it working"),
            "Up 55:L1t/sent@5/0",
            Some(10),
        ),
        step(
            10,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:L1t/sent@5/0*",
            None,
        ),
        step(
            10,
            read(&[(55, working(0.0))]),
            cancelling(55, "lists it working"),
            "Up 55:L2t/sent@10/0",
            Some(15),
        ),
        step(
            15,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:L2t/sent@10/0*",
            None,
        ),
        step(
            15,
            read(&[(55, working(0.0))]),
            cancelling(55, "lists it working"),
            "Up 55:L3t/sent@15/0",
            Some(20),
        ),
        step(
            20,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:L3t/sent@15/0*",
            None,
        ),
        step(
            20,
            read(&[(55, working(0.0))]),
            vec![
                error(
                    "Order O-55 (IB order ID 55) of a linked list sent in part stays unresolved after 3 cancels: IB lists it working; resolve it at IB",
                ),
                Action::Effect(Effect::ClearCleanupMark(55)),
            ],
            "Up",
            None,
        ),
    ]
}

// A row that lists a linked order with a working status shows TWS transmitted it, whether or not
// the library reads the status as working in the order's context: the cancel the order's open
// cancel left `Unsettled` still marks it transmitted, so its confirmation accepts it first
fn linked_listed_unsettled_is_transmitted(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            timed_out(&[55]),
            vec![timed_out_error(55)],
            "Up 55:L0/read@0",
            Some(5),
        ),
        step(5, Event::Tick, vec![reads(&[55])], "Up 55:L0/read@0*", None),
        step(
            5,
            read(&[(55, Listing::Absent)]),
            cancelling(55, ABSENT_HELD),
            "Up 55:L1/sent@5/0",
            Some(10),
        ),
        step(
            10,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:L1/sent@5/0*",
            None,
        ),
        step(
            10,
            read(&[(
                55,
                listed_as(OrderStatusKind::Submitted, 0.0, "", OrderMeaning::Unsettled),
            )]),
            cancelling(55, "lists it, without showing it working"),
            "Up 55:L2t/sent@10/0",
            Some(15),
        ),
        step(
            10,
            confirmed(55, false, true),
            vec![accepted_then_canceled(55)],
            "Up",
            None,
        ),
    ]
}

// A row of a finished status listed open settles the order at once, for an order TWS may never
// have created and for a leg of a linked list, as before a row was read with its status: probes
// are to show what such a row means
fn open_finished_rows(_start: tokio::time::Instant) -> Vec<Step> {
    let canceled = |order_id: i32| {
        Action::Effect(Effect::EmitCanceled {
            order_id,
            perm_id: 9_055,
        })
    };

    vec![
        step(
            0,
            timed_out(&[55]),
            vec![timed_out_error(55)],
            "Up 55:L0/read@0",
            Some(5),
        ),
        step(
            0,
            named(&[57, 59]),
            vec![],
            "Up 55:L0/read@0 57:U:named/read@0 59:U:named/read@0",
            Some(5),
        ),
        step(
            5,
            Event::Tick,
            vec![reads(&[55, 57, 59])],
            "Up 55:L0/read@0* 57:U:named/read@0* 59:U:named/read@0*",
            None,
        ),
        step(
            5,
            read(&[
                (55, open_finished(OrderStatusKind::Cancelled, 0.0)),
                (57, open_finished(OrderStatusKind::ApiCancelled, 0.0)),
                (59, open_finished(OrderStatusKind::Filled, 1.0)),
            ]),
            vec![
                canceled(55),
                canceled(57),
                warn(
                    "Order O-59 (IB order ID 59) filled at IB after TWS named it pending creation or answered its cancel with 10147; its fills arrive through the update stream",
                ),
                Action::Effect(Effect::ClearCleanupMark(59)),
            ],
            "Up",
            None,
        ),
    ]
}

// A row that lists an order TWS may never have created without saying it works shows TWS created
// it: the order is read again from the start, so a later absence is its first, not its second
fn unsettled_row_restarts_the_reads(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(0, named(&[55]), vec![], "Up 55:U:named/read@0", Some(5)),
        step(
            5,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/read@0*",
            None,
        ),
        step(
            5,
            read(&[(55, Listing::Absent)]),
            vec![],
            "Up 55:U:named/absent1@0",
            Some(30),
        ),
        step(
            30,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/absent1@0*",
            None,
        ),
        step(
            30,
            read(&[(
                55,
                listed_as(OrderStatusKind::Submitted, 0.0, "", OrderMeaning::Unsettled),
            )]),
            vec![],
            "Up 55:U:named/read@30/0",
            Some(35),
        ),
        step(
            35,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/read@30/0*",
            None,
        ),
        step(
            35,
            read(&[(55, Listing::Absent)]),
            vec![],
            "Up 55:U:named/absent1@30/0",
            Some(60),
        ),
    ]
}

// After a 10147 the order is rejected when two reads list it nowhere, and cancelled again if a
// read lists it working
fn linked_not_found(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            timed_out(&[55, 57]),
            vec![timed_out_error(55), timed_out_error(57)],
            "Up 55:L0/read@0 57:L0/read@0",
            Some(5),
        ),
        step(
            5,
            Event::Tick,
            vec![reads(&[55, 57])],
            "Up 55:L0/read@0* 57:L0/read@0*",
            None,
        ),
        step(
            5,
            read(&[(55, Listing::Absent), (57, Listing::Absent)]),
            [
                cancelling(55, "lists it nowhere, as it does a held order"),
                cancelling(57, "lists it nowhere, as it does a held order"),
            ]
            .concat(),
            "Up 55:L1/sent@5/0 57:L1/sent@5/0",
            Some(10),
        ),
        step(
            6,
            not_found(55, true),
            vec![Action::Effect(Effect::ClearCleanupMark(55))],
            "Up 55:L1nf/read@6/0 57:L1/sent@5/0",
            Some(10),
        ),
        step(
            6,
            not_found(57, true),
            vec![Action::Effect(Effect::ClearCleanupMark(57))],
            "Up 55:L1nf/read@6/0 57:L1nf/read@6/0",
            Some(11),
        ),
        step(
            11,
            Event::Tick,
            vec![reads(&[55, 57])],
            "Up 55:L1nf/read@6/0* 57:L1nf/read@6/0*",
            None,
        ),
        step(
            11,
            read(&[(55, Listing::Absent), (57, working(0.0))]),
            cancelling(57, "lists it working"),
            "Up 55:L1nf/absent1@6/0 57:L2nft/sent@11/0",
            Some(16),
        ),
        step(
            16,
            Event::Tick,
            vec![reads(&[57])],
            "Up 55:L1nf/absent1@6/0 57:L2nft/sent@11/0*",
            None,
        ),
        step(
            16,
            read(&[(57, finished(OrderStatusKind::Cancelled))]),
            vec![Action::Effect(Effect::EmitCanceled {
                order_id: 57,
                perm_id: 9_055,
            })],
            "Up 55:L1nf/absent1@6/0",
            Some(36),
        ),
        step(
            36,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:L1nf/absent1@6/0*",
            None,
        ),
        step(
            36,
            read(&[(55, Listing::Absent)]),
            vec![reject(55, LINKED_NOT_FOUND_REJECTION)],
            "Up",
            None,
        ),
    ]
}

// A cleanup cancel answered with 10147 before any timeout keeps the order one the machine
// cancels should IB list it later
fn cleanup_not_found_then_listed(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            not_found(55, true),
            vec![Action::Effect(Effect::ClearCleanupMark(55))],
            "Up 55:L1nf/read@0",
            Some(5),
        ),
        step(
            5,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:L1nf/read@0*",
            None,
        ),
        step(
            5,
            read(&[(55, working(0.0))]),
            cancelling(55, "lists it working"),
            "Up 55:L2nft/sent@5/0",
            Some(10),
        ),
    ]
}

// A partly filled order has its remainder cancelled; a filled one is left to its fills; an
// Inactive one gets the terminal event of its listing; the strategy's pending cancel is left to
// its answer, and a cancel that was not sent leaves the order to its next read
fn linked_listings(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(0, timed_out(&[55, 57, 59]), vec![timed_out_error(55), timed_out_error(57), timed_out_error(59)], "Up 55:L0/read@0 57:L0/read@0 59:L0/read@0", Some(5)),
        step(5, Event::Tick, vec![reads(&[55, 57, 59])], "Up 55:L0/read@0* 57:L0/read@0* 59:L0/read@0*", None),
        step(
            5,
            read(&[
                (55, working(1.0)),
                (57, finished(OrderStatusKind::Filled)),
                (59, finished(OrderStatusKind::Inactive)),
            ]),
            [
                cancelling(
                    55,
                    "lists it working, filled in part; its fills arrive through the update stream",
                ),
                vec![
                    warn(
                        "Order O-57 (IB order ID 57) filled at IB although its linked orders were rejected unsent; its fills arrive through the update stream",
                    ),
                    Action::Effect(Effect::ClearCleanupMark(57)),
                    reject(59, parse::INACTIVE_REJECTION),
                ],
            ]
            .concat(),
            "Up 55:L1t/sent@5/0",
            Some(10),
        ),
        step(10, Event::Tick, vec![reads(&[55])], "Up 55:L1t/sent@5/0*", None),
        step(
            10,
            read_with(&[(55, working(1.0))], true),
            vec![],
            "Up 55:L1t/read@10/0",
            Some(15),
        ),
        step(
            11,
            Event::CancelFailed(55),
            vec![Action::Effect(Effect::ClearCleanupMark(55))],
            "Up 55:L0t/read@10/0",
            Some(15),
        ),
        step(
            12,
            confirmed(55, true, false),
            vec![accepted_then_canceled(55)],
            "Up",
            None,
        ),
    ]
}

// TWS answers the cancel of a held order with status Cancelled, then 202, then 161. The status
// reaches the machine once, as the confirmation, which rejects the order as discarded. An open
// order listing Cancelled before it changes nothing
fn linked_held_status_first(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            timed_out(&[55]),
            vec![timed_out_error(55)],
            "Up 55:L0/read@0",
            Some(5),
        ),
        step(5, Event::Tick, vec![reads(&[55])], "Up 55:L0/read@0*", None),
        step(
            5,
            read(&[(55, Listing::Absent)]),
            cancelling(55, "lists it nowhere, as it does a held order"),
            "Up 55:L1/sent@5/0",
            Some(10),
        ),
        step(
            5,
            Event::OrderReported {
                order_id: 55,
                report: Report::OpenOrder(OrderStatusKind::Cancelled),
            },
            vec![],
            "Up 55:L1/sent@5/0",
            Some(10),
        ),
        step(
            5,
            confirmed(55, false, true),
            vec![reject(55, LINKED_HELD_DISCARDED_REJECTION)],
            "Up",
            None,
        ),
    ]
}

// A cleanup cancel that went out in time leaves the order outside the machine; its confirmation
// rejects an order Nautilus never accepted as discarded, as it does one the machine cancels. A
// confirmed strategy cancel, or a cancel of an order Nautilus accepted, emits the acceptance and
// the cancel. An order 1104 named takes the same rows: one event, one outcome, however the
// confirmation arrived
fn held_discarded_without_entry(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            confirmed(55, false, true),
            vec![reject(55, LINKED_HELD_DISCARDED_REJECTION)],
            "Up",
            None,
        ),
        step(
            1,
            confirmed(57, false, false),
            vec![accepted_then_canceled(57)],
            "Up",
            None,
        ),
        step(
            2,
            confirmed(59, true, true),
            vec![accepted_then_canceled(59)],
            "Up",
            None,
        ),
        step(
            3,
            named(&[61, 63]),
            vec![],
            "Up 61:U:named/read@3 63:U:named/read@3",
            Some(8),
        ),
        step(
            4,
            confirmed(61, false, true),
            vec![reject(61, LINKED_HELD_DISCARDED_REJECTION)],
            "Up 63:U:named/read@3",
            Some(8),
        ),
        step(
            5,
            confirmed(63, false, false),
            vec![accepted_then_canceled(63)],
            "Up",
            None,
        ),
    ]
}

// An order closed elsewhere leaves the machine; a status keeps an order of a linked list
fn closed_and_seen(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(0, named(&[55]), vec![], "Up 55:U:named/read@0", Some(5)),
        step(
            0,
            timed_out(&[57]),
            vec![timed_out_error(57)],
            "Up 55:U:named/read@0 57:L0/read@0",
            Some(5),
        ),
        step(
            1,
            seen(57, OrderStatusKind::Submitted),
            vec![],
            "Up 55:U:named/read@0 57:L0t/read@0",
            Some(5),
        ),
        step(
            2,
            Event::OrderClosed(55),
            vec![],
            "Up 57:L0t/read@0",
            Some(5),
        ),
        step(3, Event::OrderClosed(57), vec![], "Up", None),
    ]
}

// A transport drop ends the lost link of the old session: ibapi's link state turns unknown since
// the drop, and again since the reconnect, from which the reads count
fn transport_lost_while_link_lost(start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            1,
            named(&[55]),
            vec![],
            "Lost(0) 55:U:named/restore",
            Some(600),
        ),
        step(
            10,
            Event::Link(link_unknown(start, 10, 1, 0)),
            vec![link_changed("lost 10 0.0", "unknown 0 1.0")],
            "Unknown(10)#1.0 55:U:named/read@40",
            Some(45),
        ),
        step(
            20,
            Event::Link(link_unknown(start, 20, 1, 0)),
            vec![link_changed("unknown 10 1.0", "unknown 0 1.0")],
            "Unknown(20)#1.0 55:U:named/read@50",
            Some(55),
        ),
        step(
            55,
            Event::Tick,
            vec![reads(&[55])],
            "Unknown(20)#1.0 55:U:named/read@50*",
            None,
        ),
    ]
}

// A 1100 of the new session's handshake, which comes before ibapi's reconnect gap, keeps the
// link lost through that gap
fn transport_lost_then_handshake_loss(start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(0, named(&[55]), vec![], "Up 55:U:named/read@0", Some(5)),
        step(
            2,
            Event::Link(link_unknown(start, 2, 1, 0)),
            vec![link_changed("up 0.0", "unknown 0 1.0")],
            "Unknown(2)#1.0 55:U:named/read@32",
            Some(37),
        ),
        step(
            3,
            Event::Link(link_lost(start, 3, 1, 0)),
            vec![link_changed("unknown 1 1.0", "lost 0 1.0")],
            "Lost(3)#1.0 55:U:named/restore",
            Some(603),
        ),
        step(
            4,
            Event::Link(link_lost(start, 3, 1, 0)),
            vec![],
            "Lost(3)#1.0 55:U:named/restore",
            Some(603),
        ),
        step(
            60,
            Event::Link(link_up(1, 1)),
            vec![link_changed("lost 57 1.0", "up 1.1")],
            "Up#1.1 55:U:named/read@60",
            Some(65),
        ),
    ]
}

// A client that connects during an outage reads a lost link from its handshake (2110) with no
// 1100 and no up link before it: connect steps that first snapshot as a change from the unknown
// link, an order named meanwhile awaits the restore, and a 1102 starts its reads
fn first_snapshot_lost(start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(0, Event::Connected, vec![], "Unknown(0)", None),
        step(
            1,
            Event::Link(link_lost(start, 1, 0, 0)),
            vec![link_changed("unknown 1 0.0", "lost 0 0.0")],
            "Lost(1)",
            None,
        ),
        step(
            2,
            named(&[55]),
            vec![],
            "Lost(1) 55:U:named/restore",
            Some(601),
        ),
        step(
            40,
            Event::Link(link_up(0, 1)),
            vec![link_changed("lost 39 0.0", "up 0.1")],
            "Up#0.1 55:U:named/read@40",
            Some(45),
        ),
    ]
}

// A 1101 or 1102 ends the unknown link of a new session
fn transport_lost_then_restored(start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            1,
            named(&[55]),
            vec![],
            "Lost(0) 55:U:named/restore",
            Some(600),
        ),
        step(
            10,
            Event::Link(link_unknown(start, 10, 1, 0)),
            vec![link_changed("lost 10 0.0", "unknown 0 1.0")],
            "Unknown(10)#1.0 55:U:named/read@40",
            Some(45),
        ),
        step(
            15,
            Event::Link(link_up(1, 1)),
            vec![link_changed("unknown 5 1.0", "up 1.1")],
            "Up#1.1 55:U:named/read@15",
            Some(20),
        ),
    ]
}

// An order of a linked list sent in part that IB reported on is not rejected when its cancel
// draws 10147 and two reads list it nowhere: it worked, so its state needs reconciliation
fn linked_not_found_after_transmission(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            not_found(55, true),
            vec![Action::Effect(Effect::ClearCleanupMark(55))],
            "Up 55:L1nf/read@0",
            Some(5),
        ),
        step(
            5,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:L1nf/read@0*",
            None,
        ),
        step(
            5,
            read(&[(55, Listing::Absent)]),
            vec![],
            "Up 55:L1nf/absent1@0",
            Some(30),
        ),
        step(
            10,
            seen(55, OrderStatusKind::Submitted),
            vec![],
            "Up 55:L1nft/absent1@0",
            Some(30),
        ),
        step(
            30,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:L1nft/absent1@0*",
            None,
        ),
        step(
            30,
            read(&[(55, Listing::Absent)]),
            vec![
                error(
                    "Order O-55 (IB order ID 55) of a linked list sent in part was reported by IB, yet TWS answered its cancel with 10147 and IB lists it nowhere; its venue state needs reconciliation",
                ),
                Action::Effect(Effect::ClearCleanupMark(55)),
            ],
            "Up",
            None,
        ),
    ]
}

// A cancel that was not sent is not counted: the order is read again 5 s after the base and
// cancelled again
fn cancel_failed_is_not_counted(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            timed_out(&[55]),
            vec![timed_out_error(55)],
            "Up 55:L0/read@0",
            Some(5),
        ),
        step(5, Event::Tick, vec![reads(&[55])], "Up 55:L0/read@0*", None),
        step(
            5,
            read(&[(55, Listing::Absent)]),
            cancelling(55, "lists it nowhere, as it does a held order"),
            "Up 55:L1/sent@5/0",
            Some(10),
        ),
        step(
            5,
            Event::CancelFailed(55),
            vec![Action::Effect(Effect::ClearCleanupMark(55))],
            "Up 55:L0/read@5/0",
            Some(10),
        ),
        step(
            10,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:L0/read@5/0*",
            None,
        ),
        step(
            10,
            read(&[(55, Listing::Absent)]),
            cancelling(55, "lists it nowhere, as it does a held order"),
            "Up 55:L1/sent@10/0",
            Some(15),
        ),
    ]
}

// A held order that three cancels leave unanswered gets an error and is forgotten
fn linked_absent_three_times(_start: tokio::time::Instant) -> Vec<Step> {
    let absent = "lists it nowhere, as it does a held order";
    vec![
        step(
            0,
            timed_out(&[55]),
            vec![timed_out_error(55)],
            "Up 55:L0/read@0",
            Some(5),
        ),
        step(5, Event::Tick, vec![reads(&[55])], "Up 55:L0/read@0*", None),
        step(
            5,
            read(&[(55, Listing::Absent)]),
            cancelling(55, absent),
            "Up 55:L1/sent@5/0",
            Some(10),
        ),
        step(
            10,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:L1/sent@5/0*",
            None,
        ),
        step(
            10,
            read(&[(55, Listing::Absent)]),
            cancelling(55, absent),
            "Up 55:L2/sent@10/0",
            Some(15),
        ),
        step(
            15,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:L2/sent@10/0*",
            None,
        ),
        step(
            15,
            read(&[(55, Listing::Absent)]),
            cancelling(55, absent),
            "Up 55:L3/sent@15/0",
            Some(20),
        ),
        step(
            20,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:L3/sent@15/0*",
            None,
        ),
        step(
            20,
            read(&[(55, Listing::Absent)]),
            vec![error(
                "Order O-55 (IB order ID 55) of a linked list sent in part stays unresolved after 3 cancels: IB lists it nowhere, as it does a held order; resolve it at IB",
            )],
            "Up",
            None,
        ),
        // The cleanup mark stayed, so a late discard rejects the order it held
        step(
            25,
            confirmed(55, false, true),
            vec![reject(55, LINKED_HELD_DISCARDED_REJECTION)],
            "Up",
            None,
        ),
    ]
}

// A 1104 that names an order again 590 s into its check leaves too little of the 600 s limit for
// its second read, so the check gives up with an error that says so
fn late_rename_gives_up(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(0, named(&[55]), vec![], "Up 55:U:named/read@0", Some(5)),
        step(
            5,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/read@0*",
            None,
        ),
        step(
            5,
            read(&[(55, Listing::Absent)]),
            vec![],
            "Up 55:U:named/absent1@0",
            Some(30),
        ),
        step(
            30,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/absent1@0*",
            None,
        ),
        step(
            30,
            read_failed(),
            vec![reads_failing("O-55 (IB order ID 55)")],
            "Up 55:U:named/absent1@0",
            Some(31),
        ),
        step(
            590,
            named(&[55]),
            vec![],
            "Up 55:U:named/read@590/0",
            Some(595),
        ),
        step(
            595,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/read@590/0*",
            None,
        ),
        step(
            595,
            read(&[(55, Listing::Absent)]),
            vec![],
            "Up 55:U:named/absent1@590/0",
            Some(620),
        ),
        step(
            620,
            Event::Tick,
            vec![error(
                "Gave up checking IB order O-55 (IB order ID 55): its next read would fall more than 600 s after its check began; it is left as it is until the link changes, a 1104 names it, or TWS answers a strategy cancel of it with 10147",
            )],
            "Up 55:U:named/gaveup",
            None,
        ),
    ]
}

// A strategy cancel answered with 10147 starts new reads of an order whose check gave up
fn gave_up_then_not_found(start: tokio::time::Instant) -> Vec<Step> {
    let mut steps = late_rename_gives_up(start);
    steps.push(step(
        700,
        not_found(55, false),
        vec![cancel_rejected(55)],
        "Up 55:U:named/read@700",
        Some(705),
    ));
    steps
}

// A strategy cancel answered with 10147 marks an order of a linked list sent in part not found
fn linked_strategy_not_found(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            timed_out(&[55]),
            vec![timed_out_error(55)],
            "Up 55:L0/read@0",
            Some(5),
        ),
        step(
            2,
            not_found(55, false),
            vec![cancel_rejected(55)],
            "Up 55:L0nf/read@2/0",
            Some(7),
        ),
    ]
}

// An order 1104 named, or whose cancel TWS answered with 10147, that a read lists finished gets
// the event of its listing, as Gateway answers 10147 for an order finished on an earlier
// connection
fn unconfirmed_listed_finished(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            not_found(55, false),
            vec![cancel_rejected(55)],
            "Up 55:U:10147/read@0",
            Some(5),
        ),
        step(
            0,
            named(&[57, 59, 61]),
            vec![],
            "Up 55:U:10147/read@0 57:U:named/read@0 59:U:named/read@0 61:U:named/read@0",
            Some(5),
        ),
        step(
            5,
            Event::Tick,
            vec![reads(&[55, 57, 59, 61])],
            "Up 55:U:10147/read@0* 57:U:named/read@0* 59:U:named/read@0* 61:U:named/read@0*",
            None,
        ),
        step(
            5,
            read(&[
                (55, finished(OrderStatusKind::Cancelled)),
                (57, finished(OrderStatusKind::Inactive)),
                (
                    59,
                    Listing::Listed {
                        status: OrderStatusKind::Inactive,
                        perm_id: 9_059,
                        filled: 1.0,
                        completed_status: String::new(),
                        meaning: OrderMeaning::Finished,
                    },
                ),
                (61, finished(OrderStatusKind::Filled)),
            ]),
            vec![
                Action::Effect(Effect::EmitCanceled {
                    order_id: 55,
                    perm_id: 9_055,
                }),
                reject(57, parse::INACTIVE_REJECTION),
                Action::Effect(Effect::EmitCanceled {
                    order_id: 59,
                    perm_id: 9_059,
                }),
                warn(
                    "Order O-61 (IB order ID 61) filled at IB after TWS named it pending creation or answered its cancel with 10147; its fills arrive through the update stream",
                ),
                Action::Effect(Effect::ClearCleanupMark(61)),
            ],
            "Up",
            None,
        ),
    ]
}

// A completed row listed Cancelled whose completed status gives a rejection rejects the order
// with that text, as the presence check does
fn listed_rejected_by_text(_start: tokio::time::Instant) -> Vec<Step> {
    let rejected = Listing::Listed {
        status: OrderStatusKind::Cancelled,
        perm_id: 9_055,
        filled: 0.0,
        completed_status: "Rejected by System: margin".to_string(),
        meaning: OrderMeaning::Rejected { created: true },
    };
    vec![
        step(0, named(&[55]), vec![], "Up 55:U:named/read@0", Some(5)),
        step(
            5,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/read@0*",
            None,
        ),
        step(
            5,
            read(&[(55, rejected)]),
            vec![reject(55, "Rejected by System: margin")],
            "Up",
            None,
        ),
    ]
}

// A row listed ApiPending shows TWS has the order, though not created: the order is read again
// as long after the listing as its check has run, here 5 s, keeping its limit, rather than
// counted absent
fn listed_api_pending(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(0, named(&[55]), vec![], "Up 55:U:named/read@0", Some(5)),
        step(
            5,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/read@0*",
            None,
        ),
        step(
            5,
            read(&[(55, listed(OrderStatusKind::ApiPending, 0.0))]),
            vec![],
            "Up 55:U:named/api@5/0",
            Some(10),
        ),
        step(
            10,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/api@5/0*",
            None,
        ),
        step(
            10,
            read(&[(55, Listing::Absent)]),
            vec![],
            "Up 55:U:named/absent1@5/0",
            Some(35),
        ),
    ]
}

// An order a read lists working after three cancels has its cleanup mark cleared, so a late
// answer to the last cancel finds no pending cleanup cancel. A held order no read listed and IB
// never reported on keeps its mark instead, so a late discard still rejects it
fn exhausted_clears_the_mark(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            timed_out(&[55]),
            vec![timed_out_error(55)],
            "Up 55:L0/read@0",
            Some(5),
        ),
        step(5, Event::Tick, vec![reads(&[55])], "Up 55:L0/read@0*", None),
        step(
            5,
            read(&[(55, working(0.0))]),
            cancelling(55, "lists it working"),
            "Up 55:L1t/sent@5/0",
            Some(10),
        ),
        step(
            10,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:L1t/sent@5/0*",
            None,
        ),
        step(
            10,
            read(&[(55, working(0.0))]),
            cancelling(55, "lists it working"),
            "Up 55:L2t/sent@10/0",
            Some(15),
        ),
        step(
            15,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:L2t/sent@10/0*",
            None,
        ),
        step(
            15,
            read(&[(55, working(0.0))]),
            cancelling(55, "lists it working"),
            "Up 55:L3t/sent@15/0",
            Some(20),
        ),
        step(
            20,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:L3t/sent@15/0*",
            None,
        ),
        step(
            20,
            read(&[(55, working(0.0))]),
            vec![
                error(
                    "Order O-55 (IB order ID 55) of a linked list sent in part stays unresolved after 3 cancels: IB lists it working; resolve it at IB",
                ),
                Action::Effect(Effect::ClearCleanupMark(55)),
            ],
            "Up",
            None,
        ),
    ]
}

// A cleanup cancel the deadline cut mid-send leaves its mark set; the order is still handed
// over, so it is cancelled should the cut cancel never have been written. A cleanup cancel that
// failed to send hands its order over the same way, and the error says which happened
fn handed_over_with_the_mark_set(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            Event::LinkedCleanupMissed(vec![CleanupMiss {
                order_id: 55,
                client_order_id: id(55).1,
                facts: cleanup_pending(),
                cause: CleanupMissCause::TimedOut,
            }]),
            vec![timed_out_error(55)],
            "Up 55:L0/read@0",
            Some(5),
        ),
        step(
            1,
            Event::LinkedCleanupMissed(vec![CleanupMiss {
                order_id: 57,
                client_order_id: id(57).1,
                facts: OrderFacts::default(),
                cause: CleanupMissCause::SendFailed,
            }]),
            vec![error(
                "Order O-57 (IB order ID 57) can be working or held at IB without its linked orders: its cleanup cancel failed to send; it is cancelled once IB's order lists can be read",
            )],
            "Up 55:L0/read@0 57:L0/read@1",
            Some(5),
        ),
    ]
}

// A 1101 or 1102 while the link is up or unknown restarts the reads from now
fn restored_while_unknown(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            named(&[55]),
            vec![],
            "Unknown(0) 55:U:named/read@30",
            Some(35),
        ),
        step(
            10,
            Event::Link(link_up(0, 1)),
            vec![link_changed("unknown 10 0.0", "up 0.1")],
            "Up#0.1 55:U:named/read@10",
            Some(15),
        ),
        step(
            12,
            Event::Link(link_up(0, 2)),
            vec![link_changed("up 0.1", "up 0.2")],
            "Up#0.2 55:U:named/read@12",
            Some(17),
        ),
    ]
}

// An order 1104 named becomes one of a linked list sent in part when its cleanup cancel draws
// 10147 or does not go out in time
fn unconfirmed_becomes_linked(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            named(&[55, 57]),
            vec![],
            "Up 55:U:named/read@0 57:U:named/read@0",
            Some(5),
        ),
        step(
            1,
            not_found(55, true),
            vec![Action::Effect(Effect::ClearCleanupMark(55))],
            "Up 55:L1nf/read@1 57:U:named/read@0",
            Some(5),
        ),
        step(
            2,
            timed_out(&[57]),
            vec![timed_out_error(57)],
            "Up 55:L1nf/read@1 57:L0/read@2",
            Some(6),
        ),
    ]
}

// A strategy cancel that goes pending after the read asked for a cleanup cancel defers that
// cancel, checked just before it goes out, and the next read leaves the order to the strategy's
// cancel
fn linked_cancel_waits_for_strategy_cancel(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            timed_out(&[55]),
            vec![timed_out_error(55)],
            "Up 55:L0/read@0",
            Some(5),
        ),
        step(5, Event::Tick, vec![reads(&[55])], "Up 55:L0/read@0*", None),
        step(
            5,
            read(&[(55, Listing::Absent)]),
            cancelling(55, "lists it nowhere, as it does a held order"),
            "Up 55:L1/sent@5/0",
            Some(10),
        ),
        step(
            5,
            Event::CancelDue {
                order_id: 55,
                facts: OrderFacts {
                    strategy_cancel_pending: true,
                    cleanup_cancel_pending: true,
                    ..OrderFacts::default()
                },
            },
            vec![Action::Effect(Effect::ClearCleanupMark(55))],
            "Up 55:L0/read@5/0",
            Some(10),
        ),
        step(
            10,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:L0/read@5/0*",
            None,
        ),
        step(
            10,
            read_with(&[(55, Listing::Absent)], true),
            vec![],
            "Up 55:L0/read@10/0",
            Some(15),
        ),
    ]
}

// A cleanup cancel due after the link turned lost waits for the restore, whose reads ask for it
// again
fn linked_cancel_held_while_lost(start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            timed_out(&[55]),
            vec![timed_out_error(55)],
            "Up 55:L0/read@0",
            Some(5),
        ),
        step(5, Event::Tick, vec![reads(&[55])], "Up 55:L0/read@0*", None),
        step(
            5,
            read(&[(55, Listing::Absent)]),
            cancelling(55, ABSENT_HELD),
            "Up 55:L1/sent@5/0",
            Some(10),
        ),
        step(
            6,
            Event::Link(link_lost(start, 6, 0, 0)),
            vec![link_changed("up 0.0", "lost 0 0.0")],
            "Lost(6) 55:L1/restore",
            Some(606),
        ),
        step(
            6,
            Event::CancelDue {
                order_id: 55,
                facts: cleanup_pending(),
            },
            vec![Action::Effect(Effect::ClearCleanupMark(55))],
            "Lost(6) 55:L0/restore",
            Some(606),
        ),
        step(
            20,
            Event::Link(link_up(0, 1)),
            vec![link_changed("lost 14 0.0", "up 0.1")],
            "Up#0.1 55:L0/read@20",
            Some(25),
        ),
        step(
            25,
            Event::Tick,
            vec![reads(&[55])],
            "Up#0.1 55:L0/read@20*",
            None,
        ),
        step(
            25,
            read(&[(55, Listing::Absent)]),
            cancelling(55, ABSENT_HELD),
            "Up#0.1 55:L1/sent@25/20",
            Some(30),
        ),
        step(
            25,
            Event::CancelDue {
                order_id: 55,
                facts: cleanup_pending(),
            },
            vec![Action::Request(Request::CancelNow(55))],
            "Up#0.1 55:L1/sent@25/20",
            Some(30),
        ),
    ]
}

// A cleanup cancel due after the order left the machine is dropped, and its mark cleared
fn linked_cancel_dropped_once_closed(_start: tokio::time::Instant) -> Vec<Step> {
    vec![
        step(
            0,
            timed_out(&[55]),
            vec![timed_out_error(55)],
            "Up 55:L0/read@0",
            Some(5),
        ),
        step(5, Event::Tick, vec![reads(&[55])], "Up 55:L0/read@0*", None),
        step(
            5,
            read(&[(55, Listing::Absent)]),
            cancelling(55, ABSENT_HELD),
            "Up 55:L1/sent@5/0",
            Some(10),
        ),
        step(5, Event::OrderClosed(55), vec![], "Up", None),
        step(
            5,
            Event::CancelDue {
                order_id: 55,
                facts: cleanup_pending(),
            },
            vec![Action::Effect(Effect::ClearCleanupMark(55))],
            "Up",
            None,
        ),
    ]
}

#[rstest]
#[case::named_absent_twice(start_up, named_absent_twice)]
#[case::named_listed(start_up, named_listed)]
#[case::named_inactive_rejected(start_up, named_inactive_rejected)]
#[case::named_inactive_locate_held(start_up, named_inactive_locate_held)]
#[case::linked_locate_held(start_up, linked_locate_held)]
#[case::named_then_api_pending(start_up, named_then_api_pending)]
#[case::lost_during_read(start_up, lost_during_read)]
#[case::second_outage(start_lost, second_outage)]
#[case::created_on_restore(start_lost, created_on_restore)]
#[case::renamed_after_restore(start_up, renamed_after_restore)]
#[case::cancel_not_found_during_outage(start_lost, cancel_not_found_during_outage)]
#[case::reconnect_without_loss(start_up, reconnect_without_loss)]
#[case::reconnect_then_loss(start_up, reconnect_then_loss)]
#[case::reconnect_keeps_loss(start_lost, reconnect_keeps_loss)]
#[case::lost_then_connected(start_lost, lost_then_connected)]
#[case::lost_too_long(start_lost, lost_too_long)]
#[case::lost_too_long_then_named(start_lost, lost_too_long_then_named)]
#[case::ambiguous_rows(start_up, ambiguous_rows)]
#[case::linked_held(start_lost, linked_held)]
#[case::linked_listed_api_pending_or_ambiguous(start_up, linked_listed_api_pending_or_ambiguous)]
#[case::linked_stays_working(start_up, linked_stays_working)]
#[case::linked_listed_unsettled_is_transmitted(start_up, linked_listed_unsettled_is_transmitted)]
#[case::open_finished_rows(start_up, open_finished_rows)]
#[case::unsettled_row_restarts_the_reads(start_up, unsettled_row_restarts_the_reads)]
#[case::linked_not_found(start_up, linked_not_found)]
#[case::cleanup_not_found_then_listed(start_up, cleanup_not_found_then_listed)]
#[case::linked_listings(start_up, linked_listings)]
#[case::closed_and_seen(start_up, closed_and_seen)]
#[case::linked_held_status_first(start_up, linked_held_status_first)]
#[case::held_discarded_without_entry(start_up, held_discarded_without_entry)]
#[case::transport_lost_while_link_lost(start_lost, transport_lost_while_link_lost)]
#[case::transport_lost_then_handshake_loss(start_up, transport_lost_then_handshake_loss)]
#[case::transport_lost_then_restored(start_lost, transport_lost_then_restored)]
#[case::first_snapshot_lost(start_unknown, first_snapshot_lost)]
#[case::linked_not_found_after_transmission(start_up, linked_not_found_after_transmission)]
#[case::cancel_failed_is_not_counted(start_up, cancel_failed_is_not_counted)]
#[case::linked_absent_three_times(start_up, linked_absent_three_times)]
#[case::late_rename_gives_up(start_up, late_rename_gives_up)]
#[case::gave_up_then_not_found(start_up, gave_up_then_not_found)]
#[case::linked_strategy_not_found(start_up, linked_strategy_not_found)]
#[case::unconfirmed_listed_finished(start_up, unconfirmed_listed_finished)]
#[case::restored_while_unknown(start_unknown, restored_while_unknown)]
#[case::unconfirmed_becomes_linked(start_up, unconfirmed_becomes_linked)]
#[case::listed_rejected_by_text(start_up, listed_rejected_by_text)]
#[case::listed_api_pending(start_up, listed_api_pending)]
#[case::exhausted_clears_the_mark(start_up, exhausted_clears_the_mark)]
#[case::handed_over_with_the_mark_set(start_up, handed_over_with_the_mark_set)]
#[case::linked_cancel_waits_for_strategy_cancel(start_up, linked_cancel_waits_for_strategy_cancel)]
#[case::linked_cancel_held_while_lost(start_up, linked_cancel_held_while_lost)]
#[case::linked_cancel_dropped_once_closed(start_up, linked_cancel_dropped_once_closed)]
fn test_step_sequence(
    #[case] start_link: fn(tokio::time::Instant) -> Link,
    #[case] steps: fn(tokio::time::Instant) -> Vec<Step>,
) {
    let start = tokio::time::Instant::now();
    run(start_link, steps(start), start);
}

// An order whose check gave up starts new reads on a 1104 that names it or on a link change, and
// a confirmed cancel still settles it
#[rstest]
fn test_step_revives_orders_that_gave_up() {
    let start = tokio::time::Instant::now();
    let at = |secs| start + Duration::from_secs(secs);
    let mut machine = UnconfirmedOrders {
        link: link_up(0, 0),
        ..UnconfirmedOrders::default()
    };
    assert_eq!(machine.step(named(&[55]), start), vec![]);
    assert_eq!(
        machine.step(timed_out(&[57]), start),
        vec![timed_out_error(57)]
    );

    let mut failures = Vec::new();

    while let Some(wake) = machine.next_wake() {
        if machine.step(Event::Tick, wake) == vec![reads(&[55, 57])] {
            failures.extend(machine.step(read_failed(), wake));
        }
    }
    assert_eq!(
        failures,
        vec![reads_failing(
            "O-55 (IB order ID 55), O-57 (IB order ID 57)"
        )]
    );
    assert_eq!(
        summary(&machine, start),
        "Up 55:U:named/gaveup 57:L0/gaveup"
    );

    assert_eq!(machine.step(named(&[55]), at(700)), vec![]);
    assert_eq!(
        summary(&machine, start),
        "Up 55:U:named/read@700 57:L0/gaveup"
    );
    assert_eq!(
        machine.step(Event::Link(link_up(0, 1)), at(710)),
        vec![link_changed("up 0.0", "up 0.1")]
    );
    assert_eq!(
        summary(&machine, start),
        "Up#0.1 55:U:named/read@710 57:L0/read@710"
    );
    assert_eq!(
        machine.step(Event::Link(link_lost(start, 711, 0, 1)), at(711)),
        vec![link_changed("up 0.1", "lost 0 0.1")]
    );
    assert_eq!(
        machine.step(confirmed(57, false, false), at(712)),
        vec![reject(57, LINKED_HELD_DISCARDED_REJECTION)]
    );
    assert_eq!(summary(&machine, start), "Lost(711)#0.1 55:U:named/restore");
}

// Reads that keep failing are retried after 1 s, doubling to 30 s, until the next would fall
// more than 10 minutes after the base; the machine then logs the orders and leaves them
#[rstest]
fn test_step_gives_up_after_failing_reads() {
    let start = tokio::time::Instant::now();
    let mut machine = UnconfirmedOrders {
        link: link_up(0, 0),
        ..UnconfirmedOrders::default()
    };
    assert_eq!(machine.step(named(&[55, 57]), start), vec![]);
    let mut read_secs = Vec::new();
    let mut failures = Vec::new();
    let mut last = Vec::new();

    for _ in 0..100 {
        let wake = machine
            .next_wake()
            .expect("a wake-up until the machine gives up");
        let actions = machine.step(Event::Tick, wake);
        if actions == vec![reads(&[55, 57])] {
            read_secs.push(wake.duration_since(start).as_secs());
            failures.extend(machine.step(read_failed(), wake));
        } else {
            last = actions;
            break;
        }
    }

    let mut expected = vec![5, 6, 8, 12, 20, 36];
    expected.extend((66..=576).step_by(30));
    assert_eq!(read_secs, expected);
    assert_eq!(
        failures,
        vec![reads_failing(
            "O-55 (IB order ID 55), O-57 (IB order ID 57)"
        )]
    );
    assert_eq!(
        last,
        vec![
            error(
                "Gave up checking IB order O-55 (IB order ID 55): its next read would fall more than 600 s after its check began; it is left as it is until the link changes, a 1104 names it, or TWS answers a strategy cancel of it with 10147",
            ),
            error(
                "Gave up checking IB order O-57 (IB order ID 57): its next read would fall more than 600 s after its check began; it is left as it is until the link changes, a 1104 names it, or TWS answers a strategy cancel of it with 10147",
            ),
        ]
    );
    assert_eq!(
        summary(&machine, start),
        "Up 55:U:named/gaveup 57:U:named/gaveup"
    );
    assert_eq!(machine.next_wake(), None);
}

// An order TWS keeps listing ApiPending is read again after as long again as its check has run,
// from 5 s to at most 60 s apart, so 13 reads cover the 10 minutes; the check then gives up with
// an error that says TWS still lists it ApiPending
#[rstest]
fn test_step_backs_off_reads_of_an_order_listed_api_pending() {
    let start = tokio::time::Instant::now();
    let mut machine = UnconfirmedOrders {
        link: link_up(0, 0),
        ..UnconfirmedOrders::default()
    };
    assert_eq!(machine.step(named(&[55]), start), vec![]);
    let mut read_secs = Vec::new();
    let mut last = Vec::new();

    for _ in 0..200 {
        let wake = machine
            .next_wake()
            .expect("a wake-up until the machine gives up");
        let actions = machine.step(Event::Tick, wake);
        if actions == vec![reads(&[55])] {
            read_secs.push(wake.duration_since(start).as_secs());
            let listing = listed(OrderStatusKind::ApiPending, 0.0);
            assert_eq!(machine.step(read(&[(55, listing)]), wake), vec![]);
        } else {
            last = actions;
            break;
        }
    }

    assert_eq!(
        read_secs,
        [5, 10, 20, 40, 80, 140, 200, 260, 320, 380, 440, 500, 560]
    );
    assert_eq!(
        last,
        vec![error(
            "Gave up checking IB order O-55 (IB order ID 55): TWS still lists it ApiPending, not yet created, and its next read would fall more than 600 s after its check began; it is left as it is until the link changes, a 1104 names it, or TWS answers a strategy cancel of it with 10147",
        )]
    );
    assert_eq!(summary(&machine, start), "Up 55:U:named/gaveup");
    assert_eq!(machine.next_wake(), None);
}

// The order tracker and the task step the machine with their own event types, which hold exactly
// the events the performability check assigns them
// The machine holds an unknown link until connect steps the first snapshot, so the change that
// snapshot logs names no link that was up
#[rstest]
#[tokio::test(start_paused = true)]
async fn test_first_snapshot_changes_from_an_unknown_link() {
    let start = tokio::time::Instant::now();
    let mut machine = UnconfirmedOrders::default();
    let actions = machine.step(
        Event::Link(link_unknown(start, 2, 0, 0)),
        start + Duration::from_secs(2),
    );

    assert_eq!(
        actions,
        vec![link_changed("unknown 2 0.0", "unknown 0 0.0")]
    );
    assert_eq!(machine.link, link_unknown(start, 2, 0, 0));
}

#[rstest]
fn test_steppers_follow_the_narrow_event_types() {
    let tracker = [
        TrackerEvent::Connected,
        TrackerEvent::Link(link_up(0, 0)),
        TrackerEvent::OrderReported {
            order_id: 55,
            report: Report::Execution,
        },
        TrackerEvent::OrderClosed(55),
    ];
    let task = [
        TaskEvent::Tick,
        TaskEvent::ListsRead(Vec::new()),
        TaskEvent::ReadFailed(String::new()),
        TaskEvent::CancelDue {
            order_id: 55,
            facts: OrderFacts::default(),
        },
        TaskEvent::CancelFailed(55),
    ];
    let steppers: Vec<_> = tracker
        .into_iter()
        .map(Event::from)
        .chain(task.into_iter().map(Event::from))
        .map(|event| stepper(&event))
        .collect();

    assert_eq!(
        steppers,
        [
            Stepper::Tracker,
            Stepper::Tracker,
            Stepper::Tracker,
            Stepper::Tracker,
            Stepper::Task,
            Stepper::Task,
            Stepper::Task,
            Stepper::Task,
            Stepper::Task,
        ]
    );
}

// The notice handler takes each notice to the event the module doc's frame table gives it: by
// code for the link and 1104, and by ibapi's cancel reply for the answers to a cancel
#[rstest]
#[case::lost(
    1100,
    "Connectivity between IB and Trader Workstation has been lost.",
    NoticeIs::Link
)]
#[case::restored_data_lost(1101, "", NoticeIs::Link)]
#[case::restored_data_kept(1102, "", NoticeIs::Link)]
#[case::named(1104, "Pending to create 1 orders: 55", NoticeIs::NamedPending)]
#[case::not_found(
    10147,
    "OrderId 55 that needs to be cancelled is not found.",
    NoticeIs::CancelRefusal
)]
#[case::in_state(
    10148,
    "OrderId 55 that needs to be cancelled cannot be cancelled, state: PendingCancel.",
    NoticeIs::CancelRefusal
)]
#[case::inconclusive(
    161,
    "Cancel attempted when order is not in a cancellable state.  Order permId =1567012359",
    NoticeIs::CancelRefusal
)]
#[case::discarded(
    202,
    "Order Canceled - reason:Order was discarded.",
    NoticeIs::Discarded
)]
#[case::cancelled(202, "Order Canceled - reason:", NoticeIs::Other)]
#[case::cancel_refused(
    10363,
    "Non-ASCII symbol in field CancelOrderRequest.orderCancel.extOperator",
    NoticeIs::Other
)]
#[case::rejected(201, "Order rejected - reason:", NoticeIs::Other)]
#[case::farm(2104, "Market data farm connection is OK:usfarm", NoticeIs::Other)]
fn test_notices_map_to_events(
    #[case] code: i32,
    #[case] message: &str,
    #[case] expected: NoticeIs,
) {
    let notice = Notice {
        request_id: None,
        code,
        message: message.to_string(),
        error_time: None,
        advanced_order_reject_json: None,
    };

    assert_eq!(NoticeIs::of(&notice), expected);
}

// Whether a tick at `at` acts: returns an action or changes the state
fn tick_acts(machine: &UnconfirmedOrders, at: tokio::time::Instant) -> bool {
    let mut ticked = machine.clone();
    let actions = ticked.step(Event::Tick, at);
    !actions.is_empty()
        || ticked.link != machine.link
        || ticked.link_warned != machine.link_warned
        || ticked.entries != machine.entries
        || ticked.read_in_flight != machine.read_in_flight
        || ticked.not_before != machine.not_before
        || ticked.retry_delay != machine.retry_delay
        || ticked.reads_failing != machine.reads_failing
}

// `next_wake` is the first time a tick acts: a tick then acts and a tick 1 ms before it does not,
// and with no wake-up no tick acts, even a day later. Every condition on time a tick row reads
// holds from its threshold on, so the first tick that acts falls at a threshold
fn assert_wakes_for_the_first_tick_that_acts(
    machine: &UnconfirmedOrders,
    start: tokio::time::Instant,
    label: &dyn Fn() -> String,
) {
    match machine.next_wake() {
        Some(wake) => {
            assert!(
                tick_acts(machine, wake),
                "no tick acts at the wake-up in {}",
                label()
            );
            assert!(
                !tick_acts(machine, wake - Duration::from_millis(1)),
                "a tick acts before the wake-up in {}",
                label()
            );
        }
        None => assert!(
            !tick_acts(machine, start + Duration::from_secs(86_400)),
            "a tick acts with no wake-up in {}",
            label()
        ),
    }
}

// `next_wake` ties the timers to the rows in every state the exhaustive test enumerates: one
// order in every kind and phase, and the sampled pairs, under every link and read state
#[rstest]
fn test_next_wake_is_the_first_tick_that_acts() {
    let start = tokio::time::Instant::now();
    let (order_id, client_order_id) = id(55);
    let singles = std::iter::once(Vec::new()).chain(
        all_entries(start, client_order_id)
            .into_iter()
            .map(|entry| vec![(order_id, entry)]),
    );
    let pairs = all_entries(start, client_order_id)
        .into_iter()
        .step_by(5)
        .flat_map(|first| {
            all_entries(start, ClientOrderId::from("O-57"))
                .into_iter()
                .step_by(7)
                .map(move |second| vec![(order_id, first), (57, second)])
        });
    let mut states = 0_usize;

    for entries in singles.chain(pairs) {
        for (link, link_warned) in all_links(start) {
            for (read_in_flight, not_before, retry_delay, reads_failing) in all_reads(start) {
                let machine = UnconfirmedOrders {
                    link,
                    link_warned,
                    entries: entries.iter().copied().collect(),
                    read_in_flight,
                    not_before,
                    retry_delay,
                    reads_failing,
                };
                let label = || {
                    format!(
                        "{link:?}/{link_warned} reads {read_in_flight}/{not_before:?} {entries:?}"
                    )
                };
                assert_wakes_for_the_first_tick_that_acts(&machine, start, &label);
                states += 1;
            }
        }
    }
    assert_eq!(states, 83_560, "states checked");
}

fn facts_with(bits: u8) -> OrderFacts {
    OrderFacts {
        accepted: bits & 1 != 0,
        has_fills: bits & 2 != 0,
        strategy_cancel_pending: bits & 4 != 0,
        cleanup_cancel_pending: bits & 8 != 0,
        locate_held: bits & 16 != 0,
    }
}

fn reads_at(start: tokio::time::Instant, base: u64, limit_base: u64, reading: bool) -> Reads {
    Reads {
        base: start + Duration::from_secs(base),
        limit_base: start + Duration::from_secs(limit_base),
        reading,
    }
}

fn all_statuses() -> Vec<OrderStatusKind> {
    vec![
        OrderStatusKind::ApiPending,
        OrderStatusKind::PendingSubmit,
        OrderStatusKind::PendingCancel,
        OrderStatusKind::PreSubmitted,
        OrderStatusKind::Submitted,
        OrderStatusKind::ApiCancelled,
        OrderStatusKind::Cancelled,
        OrderStatusKind::Filled,
        OrderStatusKind::Inactive,
        OrderStatusKind::Unknown("Parked".to_string()),
    ]
}

// One value per class of the conditions on facts: nothing, accepted, or filled, each with or
// without a strategy cancel and a cleanup cancel pending, and with or without the locate hold.
// Accepted and filled together reads as accepted alone, as no condition, change, or text tells
// them apart
fn all_facts() -> Vec<OrderFacts> {
    let mut facts = Vec::new();

    for (accepted, has_fills) in [(false, false), (true, false), (false, true)] {
        for strategy_cancel_pending in [false, true] {
            for cleanup_cancel_pending in [false, true] {
                for locate_held in [false, true] {
                    facts.push(OrderFacts {
                        accepted,
                        has_fills,
                        strategy_cancel_pending,
                        cleanup_cancel_pending,
                        locate_held,
                    });
                }
            }
        }
    }
    facts
}

// One listing per class, and the variants of a class whose text differs: a working row filled in
// part, and a rejection by completed status text or by an Inactive status. A row listed with
// nothing that settles it is ambiguous, as is a row `Unsettled`
fn class_listings() -> Vec<Listing> {
    vec![
        Listing::Absent,
        Listing::Ambiguous,
        listed_as(OrderStatusKind::Submitted, 0.0, "", OrderMeaning::Unsettled),
        listed(OrderStatusKind::Unknown("Parked".to_string()), 0.0),
        listed(OrderStatusKind::ApiPending, 0.0),
        working(0.0),
        working(1.0),
        finished(OrderStatusKind::Filled),
        Listing::Listed {
            status: OrderStatusKind::Cancelled,
            perm_id: 9_055,
            filled: 0.0,
            completed_status: "Rejected by System: margin".to_string(),
            meaning: OrderMeaning::Rejected { created: true },
        },
        finished(OrderStatusKind::Inactive),
        finished(OrderStatusKind::Cancelled),
    ]
}

// The meanings `order_meaning` gives a listed row or the status that follows it, which a listing
// can carry: each class a meaning gives, and the meanings that leave a row to its status
fn all_meanings() -> Vec<OrderMeaning> {
    vec![
        OrderMeaning::Unsettled,
        OrderMeaning::AwaitingCreation,
        OrderMeaning::Working { hold: None },
        OrderMeaning::CancelInFlight,
        OrderMeaning::Filled,
        OrderMeaning::Cancelled { discarded: false },
        OrderMeaning::Rejected { created: true },
        OrderMeaning::Finished,
        OrderMeaning::Inactive,
        OrderMeaning::Unmodeled,
    ]
}

// What tells listings apart for the machine: the class, and within it what changes an action's
// text, which is the part filled of a working row and the reason of a rejected one. An Inactive
// listing of an order held for a short-sale locate is working, with that reason
fn listing_variant(listing: &Listing, facts: OrderFacts) -> (ListedIs, bool, Option<String>) {
    let class = ListedIs::of(listing, facts);
    let filled = class == ListedIs::Working
        && matches!(listing, Listing::Listed { filled, .. } if *filled > 0.0);
    // The reason a rejection takes, as `rejection` gives it
    let reason = (class == ListedIs::Rejected).then(|| match listed_outcome(listing) {
        Some(ListedOutcome::Rejected(reason)) => reason.to_string(),
        _ => parse::INACTIVE_REJECTION.to_string(),
    });
    (class, filled, reason)
}

// The listing classifier gives each row the class the mapping says. A row of a working status
// takes the class of its meaning; a row of a status the API does not model, or of a finished
// status, keeps the class of its status and text for every order, whatever its meaning; an
// Inactive row of an order held for a short-sale locate is working
#[rstest]
#[case::absent(Listing::Absent, false, ListedIs::Absent)]
#[case::ambiguous(Listing::Ambiguous, false, ListedIs::Ambiguous)]
#[case::working(listed_as(OrderStatusKind::Submitted, 0.0, "", OrderMeaning::Working { hold: None }), false, ListedIs::Working)]
#[case::pre_submitted_trigger(listed_as(OrderStatusKind::PreSubmitted, 0.0, "", OrderMeaning::Working { hold: Some(Hold::Trigger) }), false, ListedIs::Working)]
#[case::cancel_in_flight(
    listed_as(OrderStatusKind::PendingCancel, 0.0, "", OrderMeaning::CancelInFlight),
    false,
    ListedIs::Working
)]
#[case::working_unsettled(
    listed_as(OrderStatusKind::Submitted, 0.0, "", OrderMeaning::Unsettled),
    false,
    ListedIs::Unsettled
)]
#[case::pending_submit_unsettled(
    listed_as(OrderStatusKind::PendingSubmit, 0.0, "", OrderMeaning::Unsettled),
    false,
    ListedIs::Unsettled
)]
#[case::pending_cancel_unsettled(
    listed_as(OrderStatusKind::PendingCancel, 0.0, "", OrderMeaning::Unsettled),
    false,
    ListedIs::Unsettled
)]
#[case::api_pending(
    listed_as(OrderStatusKind::ApiPending, 0.0, "", OrderMeaning::Unsettled),
    false,
    ListedIs::ApiPending
)]
#[case::api_pending_awaiting_creation(
    listed_as(OrderStatusKind::ApiPending, 0.0, "", OrderMeaning::AwaitingCreation),
    false,
    ListedIs::ApiPending
)]
#[case::unmodeled_open(listed_as(OrderStatusKind::Unknown("Parked".to_string()), 0.0, "", OrderMeaning::Unmodeled), false, ListedIs::Unmodeled)]
#[case::unmodeled_completed(listed_as(OrderStatusKind::Unknown("Parked".to_string()), 0.0, "", OrderMeaning::Finished), false, ListedIs::Unmodeled)]
#[case::filled_open(
    listed_as(OrderStatusKind::Filled, 1.0, "", OrderMeaning::Unsettled),
    false,
    ListedIs::Filled
)]
#[case::filled_completed(
    listed_as(OrderStatusKind::Filled, 1.0, "", OrderMeaning::Filled),
    false,
    ListedIs::Filled
)]
#[case::filled_with_nothing_filled(
    listed_as(OrderStatusKind::Filled, 0.0, "", OrderMeaning::Finished),
    false,
    ListedIs::Filled
)]
#[case::cancelled_open(
    listed_as(OrderStatusKind::Cancelled, 0.0, "", OrderMeaning::Unsettled),
    false,
    ListedIs::Canceled
)]
#[case::api_cancelled_open(
    listed_as(OrderStatusKind::ApiCancelled, 0.0, "", OrderMeaning::Unsettled),
    false,
    ListedIs::Canceled
)]
#[case::cancelled_by_trader(listed_as(OrderStatusKind::Cancelled, 0.0, "Cancelled by Trader", OrderMeaning::Cancelled { discarded: false }), false, ListedIs::Canceled)]
#[case::cancelled_other_text(
    listed_as(
        OrderStatusKind::Cancelled,
        0.0,
        "Order expired",
        OrderMeaning::Finished
    ),
    false,
    ListedIs::Canceled
)]
#[case::rejected_by_system(listed_as(OrderStatusKind::Cancelled, 0.0, "Rejected by System: margin", OrderMeaning::Rejected { created: true }), false, ListedIs::Rejected)]
#[case::api_cancelled_rejected_by_text(
    listed_as(
        OrderStatusKind::ApiCancelled,
        0.0,
        "Rejected by System: margin",
        OrderMeaning::Finished
    ),
    false,
    ListedIs::Rejected
)]
#[case::cancelled_after_a_fill_with_rejection_text(
    listed_as(
        OrderStatusKind::Cancelled,
        1.0,
        "Rejected by System: margin",
        OrderMeaning::Finished
    ),
    false,
    ListedIs::Canceled
)]
#[case::inactive(
    listed_as(OrderStatusKind::Inactive, 0.0, "", OrderMeaning::Unsettled),
    false,
    ListedIs::Rejected
)]
#[case::inactive_completed(
    listed_as(OrderStatusKind::Inactive, 0.0, "", OrderMeaning::Finished),
    false,
    ListedIs::Rejected
)]
// A working status with a meaning only a status gives, which no working row has, falls through to
// the status mapping, which reads it as working
#[case::working_status_with_a_filled_meaning(
    listed_as(OrderStatusKind::Submitted, 0.0, "", OrderMeaning::Filled),
    false,
    ListedIs::Working
)]
#[case::working_status_with_a_cancelled_meaning(listed_as(OrderStatusKind::Submitted, 0.0, "", OrderMeaning::Cancelled { discarded: false }), false, ListedIs::Working)]
#[case::working_status_with_a_rejected_meaning(listed_as(OrderStatusKind::Submitted, 0.0, "", OrderMeaning::Rejected { created: true }), false, ListedIs::Working)]
#[case::working_status_with_an_awaiting_creation_meaning(
    listed_as(OrderStatusKind::Submitted, 0.0, "", OrderMeaning::AwaitingCreation),
    false,
    ListedIs::Working
)]
// Only the machine's fact that IB's last status held the order for a locate makes an Inactive row
// working, whatever the meaning says
#[case::inactive_with_a_locate_meaning_and_no_locate_fact(listed_as(OrderStatusKind::Inactive, 0.0, "", OrderMeaning::Working { hold: Some(Hold::Locate) }), false, ListedIs::Rejected)]
#[case::inactive_for_a_locate(listed_as(OrderStatusKind::Inactive, 0.0, "", OrderMeaning::Working { hold: Some(Hold::Locate) }), true, ListedIs::Working)]
#[case::inactive_after_a_fill(
    listed_as(OrderStatusKind::Inactive, 1.0, "", OrderMeaning::Finished),
    false,
    ListedIs::Canceled
)]
#[case::inactive_rejected_by_text(
    listed_as(
        OrderStatusKind::Inactive,
        0.0,
        "Rejected by System: margin",
        OrderMeaning::Finished
    ),
    false,
    ListedIs::Rejected
)]
fn test_listing_classes(
    #[case] listing: Listing,
    #[case] locate_held: bool,
    #[case] expected: ListedIs,
) {
    let facts = OrderFacts {
        locate_held,
        ..OrderFacts::default()
    };

    assert_eq!(ListedIs::of(&listing, facts), expected);
}

// The listings the exhaustive test steps hold every class and text variant that any listing has
#[rstest]
fn test_listing_classes_cover_every_listing() {
    let variants = |listings: Vec<Listing>| -> Vec<_> {
        listings
            .iter()
            .flat_map(|listing| {
                [false, true].map(|locate_held| {
                    let facts = OrderFacts {
                        locate_held,
                        ..OrderFacts::default()
                    };
                    listing_variant(listing, facts)
                })
            })
            .collect()
    };
    let mut all = variants(all_listings());
    let mut stepped = variants(class_listings());
    for variants in [&mut all, &mut stepped] {
        variants.sort_by_key(|variant| format!("{variant:?}"));
        variants.dedup();
    }
    assert_eq!(stepped, all);
}

fn all_listings() -> Vec<Listing> {
    let mut listings = vec![Listing::Absent, Listing::Ambiguous];

    for status in all_statuses() {
        for filled in [0.0, 1.0] {
            for completed_status in ["", "Rejected by System: margin"] {
                for meaning in all_meanings() {
                    listings.push(Listing::Listed {
                        status: status.clone(),
                        perm_id: 9_055,
                        filled,
                        completed_status: completed_status.to_string(),
                        meaning,
                    });
                }
            }
        }
    }
    listings
}

// Every phase with reads based at 0 or at 590 with their limit at 0, read or not
fn all_phases(start: tokio::time::Instant) -> Vec<Phase> {
    let mut phases = vec![Phase::AwaitingRestore, Phase::GaveUp];

    for (base, reading) in [(0, false), (0, true), (590, false), (590, true)] {
        let reads = reads_at(start, base, 0, reading);
        phases.push(Phase::AwaitingRead(reads));
        phases.push(Phase::AbsentOnce(reads));
        phases.push(Phase::CancelSent(reads));
        phases.push(Phase::ListedApiPending(reads));
    }
    phases
}

fn all_entries(start: tokio::time::Instant, client_order_id: ClientOrderId) -> Vec<Entry> {
    let mut entries = Vec::new();

    for reason in [
        UnconfirmedReason::NamedPending,
        UnconfirmedReason::CancelNotFound,
    ] {
        for phase in all_phases(start) {
            entries.push(Entry {
                client_order_id,
                kind: Kind::Unconfirmed(reason),
                phase,
            });
        }
    }

    for phase in all_phases(start) {
        for cancels in [0, 1, LINKED_CANCEL_ATTEMPTS] {
            for not_found in [false, true] {
                for transmitted in [false, true] {
                    entries.push(Entry {
                        client_order_id,
                        kind: Kind::Linked {
                            cancels,
                            not_found,
                            transmitted,
                        },
                        phase,
                    });
                }
            }
        }
    }
    entries
}

// The link the machine holds, and whether it warned of its loss: up, lost since the start, lost
// and warned, unknown since the start, whose window ends at 30 s, and in a state ibapi added
fn all_links(start: tokio::time::Instant) -> Vec<(Link, bool)> {
    vec![
        (link_up(0, 1), false),
        (link_lost(start, 0, 0, 0), false),
        (link_lost(start, 0, 0, 0), true),
        (link_unknown(start, 0, 0, 0), false),
        (link_unmodeled(0, 1), false),
    ]
}

// Each read in flight or not, with no delay or one until 3 s, and failing or not. A failure
// doubles the retry delay, so the reads that fail carry 16 s, which doubles past the 30 s cap,
// and the others the first delay of 1 s
fn all_reads(
    start: tokio::time::Instant,
) -> Vec<(bool, Option<tokio::time::Instant>, Duration, bool)> {
    let mut reads = Vec::new();

    for read_in_flight in [false, true] {
        for not_before in [None, Some(start + Duration::from_secs(3))] {
            for (retry_delay, failing) in
                [(READ_RETRY_DELAY, false), (Duration::from_secs(16), true)]
            {
                reads.push((read_in_flight, not_before, retry_delay, failing));
            }
        }
    }
    reads
}

// The events of the link and the reads, at seconds from the start: ibapi's link state as each
// link of `all_links` holds it, which changes nothing, and as a change to each kind of link
fn link_and_read_events(start: tokio::time::Instant) -> Vec<(u64, Event)> {
    let mut events = vec![
        (1, Event::Connected),
        (1, Event::Link(link_up(0, 1))),
        (1, Event::Link(link_lost(start, 0, 0, 0))),
        (1, Event::Link(link_unknown(start, 0, 0, 0))),
        (1, Event::Link(link_unmodeled(0, 1))),
        (1, Event::Link(link_up(0, 2))),
        (1, Event::Link(link_lost(start, 1, 0, 1))),
        (1, Event::Link(link_unknown(start, 1, 1, 1))),
        (1, Event::Link(link_unmodeled(1, 2))),
        (5, read_failed()),
    ];
    events.extend([0, 5, 30, 600, 620, 650].map(|at| (at, Event::Tick)));
    events
}

// Every event about order 55, at seconds from the start
fn order_events() -> Vec<(u64, Event)> {
    let (order_id, client_order_id) = id(55);
    let mut events = vec![
        (1, named(&[55])),
        (1, Event::OrderClosed(order_id)),
        (1, Event::CancelFailed(order_id)),
        (
            1,
            Event::OrderReported {
                order_id,
                report: Report::Execution,
            },
        ),
    ];

    for status in all_statuses() {
        for report in [Report::Status(status.clone()), Report::OpenOrder(status)] {
            events.push((1, Event::OrderReported { order_id, report }));
        }
    }

    for facts in all_facts() {
        events.push((1, Event::CancelConfirmed { order_id, facts }));
        events.push((1, Event::CancelDue { order_id, facts }));
        for cause in [CleanupMissCause::TimedOut, CleanupMissCause::SendFailed] {
            events.push((
                1,
                Event::LinkedCleanupMissed(vec![CleanupMiss {
                    order_id,
                    client_order_id,
                    facts,
                    cause,
                }]),
            ));
        }

        for code in [10147, 10148, 161, 200] {
            events.push((1, refused(order_id, code, facts)));
        }
        events.push((1, refused_unmodeled(order_id, facts)));

        for listing in class_listings() {
            events.push((
                5,
                Event::ListsRead(vec![OrderRead {
                    order_id,
                    listing,
                    facts,
                }]),
            ));
        }
    }
    events
}

fn event_client_order_id(event: &Event, order_id: i32) -> Option<ClientOrderId> {
    match event {
        Event::NamedPending(orders) => orders
            .iter()
            .find(|(id, _)| *id == order_id)
            .map(|(_, client_order_id)| *client_order_id),
        Event::CancelRefused {
            client_order_id, ..
        } => Some(*client_order_id),
        Event::LinkedCleanupMissed(orders) => orders
            .iter()
            .find(|order| order.order_id == order_id)
            .map(|order| order.client_order_id),
        Event::Connected
        | Event::Link(_)
        | Event::OrderReported { .. }
        | Event::OrderClosed(_)
        | Event::CancelConfirmed { .. }
        | Event::CancelDue { .. }
        | Event::CancelFailed(_)
        | Event::ListsRead(_)
        | Event::ReadFailed(_)
        | Event::Tick => None,
    }
}

// Applies a change as its documentation states it, written apart from the machine's own code so
// that the two check each other
fn replay(
    machine: &mut UnconfirmedOrders,
    change: Change,
    subject: Subject,
    event: &Event,
    now: tokio::time::Instant,
) {
    let base = match machine.link.tws {
        Tws::Up => Some(now),
        Tws::Lost { .. } => None,
        Tws::Unknown { since } => {
            Some((tokio::time::Instant::from_std(since) + Duration::from_secs(30)).max(now))
        }
        Tws::Unmodeled => Some(now + Duration::from_secs(30)),
    };
    let fresh = base.map_or(Phase::AwaitingRestore, |base| {
        Phase::AwaitingRead(Reads {
            base,
            limit_base: base,
            reading: false,
        })
    });

    match change {
        Change::TakeLink => {
            let Event::Link(link) = event else {
                panic!("link taken from {event:?}");
            };
            machine.link = *link;
            machine.link_warned = false;
        }
        Change::LinkWarned => {
            assert!(
                matches!(machine.link.tws, Tws::Lost { .. }),
                "warned while {:?}",
                machine.link
            );
            machine.link_warned = true;
        }
        Change::RestartOrders | Change::ReadDone => {
            machine.read_in_flight = false;
            machine.not_before = None;
            machine.retry_delay = Duration::from_secs(1);
            machine.reads_failing = false;
        }
        Change::ReadStarted => machine.read_in_flight = true,
        Change::ReadsFailing => machine.reads_failing = true,
        Change::ReadsDelayed => {
            machine.read_in_flight = false;
            machine.not_before = Some(now + machine.retry_delay);
            machine.retry_delay = (machine.retry_delay * 2).min(Duration::from_secs(30));
        }
        Change::ReadsCleared => {
            for entry in machine.entries.values_mut() {
                if let Phase::AwaitingRead(reads)
                | Phase::AbsentOnce(reads)
                | Phase::CancelSent(reads)
                | Phase::ListedApiPending(reads) = &mut entry.phase
                {
                    reads.reading = false;
                }
            }
        }
        Change::Forget => {
            let Subject::Order(order_id) = subject else {
                panic!("{change:?} on {subject:?}");
            };
            machine.entries.remove(&order_id);
        }
        Change::Enter(new) => {
            let Subject::Order(order_id) = subject else {
                panic!("{change:?} on {subject:?}");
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
            machine.entries.insert(
                order_id,
                Entry {
                    client_order_id: event_client_order_id(event, order_id).unwrap(),
                    kind,
                    phase: fresh,
                },
            );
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
                panic!("{change:?} on {subject:?}");
            };
            let entry = machine
                .entries
                .get_mut(&order_id)
                .unwrap_or_else(|| panic!("{change:?} on a missing order"));
            let reads = entry.reads();
            let limit_base = reads.map_or(now, |reads| reads.limit_base);
            let cancels = match &mut entry.kind {
                Kind::Linked { cancels, .. } => Some(cancels),
                Kind::Unconfirmed(_) => None,
            };

            match change {
                Change::StartReads => entry.phase = fresh,
                Change::ToAwaitingRestore => entry.phase = Phase::AwaitingRestore,
                Change::StartReadsKeepingLimit => {
                    entry.phase = match (base, reads) {
                        (Some(base), Some(reads)) => Phase::AwaitingRead(Reads {
                            base,
                            limit_base: reads.limit_base,
                            reading: false,
                        }),
                        _ => fresh,
                    };
                }
                Change::ToListedApiPending => {
                    entry.phase = match (base, reads) {
                        (Some(base), Some(reads)) => Phase::ListedApiPending(Reads {
                            base,
                            limit_base: reads.limit_base,
                            reading: false,
                        }),
                        (None, _) => Phase::AwaitingRestore,
                        (Some(_), None) => panic!("ListedApiPending needs reads"),
                    };
                }
                Change::ToAbsentOnce => {
                    let reads = reads.expect("AbsentOnce needs reads");
                    entry.phase = Phase::AbsentOnce(Reads {
                        reading: false,
                        ..reads
                    });
                }
                Change::ToGaveUp => entry.phase = Phase::GaveUp,
                Change::CountCancelSent => {
                    entry.phase = Phase::CancelSent(Reads {
                        base: now,
                        limit_base,
                        reading: false,
                    });
                    *cancels.expect("a linked order") += 1;
                }
                Change::UncountUnsentCancel => {
                    let Phase::CancelSent(reads) = entry.phase else {
                        panic!("UncountUnsentCancel from {:?}", entry.phase);
                    };
                    entry.phase = Phase::AwaitingRead(reads);
                    let cancels = cancels.expect("a linked order");
                    *cancels = cancels.saturating_sub(1);
                }
                Change::UncountCancel => {
                    let cancels = cancels.expect("a linked order");
                    *cancels = cancels.saturating_sub(1);
                }
                Change::MarkReading | Change::UnmarkReading => {
                    if let Phase::AwaitingRead(reads)
                    | Phase::AbsentOnce(reads)
                    | Phase::CancelSent(reads)
                    | Phase::ListedApiPending(reads) = &mut entry.phase
                    {
                        reads.reading = change == Change::MarkReading;
                    }
                }
                Change::SetReason(new) => {
                    let Kind::Unconfirmed(reason) = &mut entry.kind else {
                        panic!("a reason for {:?}", entry.kind);
                    };
                    *reason = new;
                }
                Change::MarkNotFound | Change::MarkTransmitted => {
                    let Kind::Linked {
                        not_found,
                        transmitted,
                        ..
                    } = &mut entry.kind
                    else {
                        panic!("{change:?} for {:?}", entry.kind);
                    };

                    if change == Change::MarkNotFound {
                        *not_found = true;
                    } else {
                        *transmitted = true;
                    }
                }
                Change::CancelsAtLeastOne => {
                    let cancels = cancels.expect("a linked order");
                    *cancels = (*cancels).max(1);
                }
                _ => unreachable!("handled above"),
            }
        }
    }
}

// The rejection reason a row's `Why` gives, stated apart from the machine's code
fn expected_rejection(why: Why, entry: Option<Entry>, event: &Event, order_id: i32) -> String {
    match why {
        Why::EntryReason => match entry.map(|entry| entry.kind) {
            Some(Kind::Unconfirmed(UnconfirmedReason::NamedPending)) => {
                PENDING_CREATION_REJECTION.to_string()
            }
            Some(Kind::Unconfirmed(UnconfirmedReason::CancelNotFound)) => {
                CANCEL_NOT_FOUND_REJECTION.to_string()
            }
            other => panic!("an entry reason for {other:?}"),
        },
        Why::HeldDiscarded => LINKED_HELD_DISCARDED_REJECTION.to_string(),
        Why::LinkedNotFound => LINKED_NOT_FOUND_REJECTION.to_string(),
        Why::Listed => {
            let Event::ListsRead(reads) = event else {
                panic!("a listed rejection on {event:?}");
            };
            let read = reads.iter().find(|read| read.order_id == order_id).unwrap();
            let Listing::Listed {
                status,
                filled,
                completed_status,
                ..
            } = &read.listing
            else {
                panic!("a listed rejection of {:?}", read.listing);
            };
            let finished = matches!(
                status,
                OrderStatusKind::Cancelled
                    | OrderStatusKind::ApiCancelled
                    | OrderStatusKind::Inactive
            );

            if finished && *filled == 0.0 && completed_status.starts_with("Rejected") {
                completed_status.clone()
            } else if *status == OrderStatusKind::Inactive && *filled == 0.0 {
                "IB reports Inactive after a venue notice".to_string()
            } else {
                panic!("no rejection for {:?}", read.listing)
            }
        }
    }
}

// Whether `action` is the value a row's action gives: every field the event or the entry before
// determines is compared; warnings and errors must name the order, and gaps the row
fn action_holds(
    action: &Action,
    row_action: Do,
    row: &Transition,
    subject: Subject,
    entry: Option<Entry>,
    event: &Event,
) -> bool {
    let order_id = match subject {
        Subject::Order(order_id) => order_id,
        Subject::Link | Subject::Reads => 0,
    };
    let names_order = |text: &str| match subject {
        Subject::Link | Subject::Reads => true,
        Subject::Order(_) => text.contains(&format!("(IB order ID {order_id})")),
    };

    match (action, row_action) {
        (Action::Request(Request::ReadOrderLists(ids)), Do::ReadOrderLists) => !ids.is_empty(),
        (Action::Request(Request::SendCancel(id)), Do::SendCancel)
        | (Action::Request(Request::CancelNow(id)), Do::CancelNow)
        | (Action::Effect(Effect::RunPresenceCheck(id)), Do::RunPresenceCheck)
        | (Action::Effect(Effect::EmitAcceptedThenCanceled(id)), Do::EmitAcceptedThenCanceled)
        | (Action::Effect(Effect::MarkCleanupCancel(id)), Do::MarkCleanupCancel)
        | (Action::Effect(Effect::ClearCleanupMark(id)), Do::ClearCleanupMark) => *id == order_id,
        (
            Action::Effect(Effect::EmitRejected {
                order_id: id,
                reason,
            }),
            Do::Reject(why),
        ) => *id == order_id && *reason == expected_rejection(why, entry, event, order_id),
        (
            Action::Effect(Effect::EmitCanceled {
                order_id: id,
                perm_id,
            }),
            Do::EmitCanceled,
        ) => *id == order_id && *perm_id == 9_055,
        (
            Action::Effect(Effect::EmitCancelRejected {
                order_id: id,
                reason,
            }),
            Do::EmitCancelRejected,
        ) => {
            let Event::CancelRefused { message, .. } = event else {
                return false;
            };
            *id == order_id && reason == message
        }
        (Action::Log(Log::Info(text)), Do::Info(Say::LinkChanged)) => {
            text.starts_with("TWS's link to IB is ")
        }
        (Action::Log(Log::Warn(text)), Do::Warn(_))
        | (Action::Log(Log::Error(text)), Do::Error(_)) => names_order(text),
        (Action::Log(Log::SpecGap { event: text, .. }), Do::SpecGap) => {
            text.contains(&format!("row {}", row.name))
        }
        _ => false,
    }
}

// Who steps the machine with an event, and so performs the actions the step returns
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stepper {
    // `OrderTrackerState::step_unconfirmed`, which only logs
    Tracker,
    // The execution session's notice, update, and command handlers, which also perform effects
    Session,
    // The unconfirmed orders task, which also performs requests
    Task,
}

impl Stepper {
    fn performs(self, action: &Action) -> bool {
        match action {
            Action::Log(_) => true,
            Action::Effect(_) => self != Self::Tracker,
            Action::Request(_) => self == Self::Task,
        }
    }
}

fn stepper(event: &Event) -> Stepper {
    match event {
        Event::Connected | Event::Link(_) | Event::OrderReported { .. } | Event::OrderClosed(_) => {
            Stepper::Tracker
        }
        Event::Tick
        | Event::ListsRead(_)
        | Event::ReadFailed(_)
        | Event::CancelDue { .. }
        | Event::CancelFailed(_) => Stepper::Task,
        Event::NamedPending(_)
        | Event::CancelRefused { .. }
        | Event::LinkedCleanupMissed(_)
        | Event::CancelConfirmed { .. } => Stepper::Session,
    }
}

// A row that applied to a subject, with the subject's entry before it
struct Visit {
    subject: Subject,
    row: &'static Transition,
    entry: Option<Entry>,
}

// The subjects `event` reaches, in the order the step takes them, each with the one row whose
// conditions hold, and the state the rows' changes, replayed, leave. Written apart from the
// machine's walk: each subject's case reads the state the rows before it left, and a case where
// no row or more than one row holds fails
fn walk(
    machine: &UnconfirmedOrders,
    event: &Event,
    now: tokio::time::Instant,
    label: &dyn Fn() -> String,
) -> (UnconfirmedOrders, Vec<Visit>) {
    let mut expected = machine.clone();
    let mut visits = Vec::new();
    let mut visit =
        |expected: &mut UnconfirmedOrders, on, subject, input, case: Option<Case<'_>>| {
            visit_subject(
                expected,
                &mut visits,
                on,
                subject,
                input,
                case,
                event,
                now,
                label,
            );
        };
    let none = OrderInput::default();

    match event {
        Event::Connected => visit(&mut expected, On::SessionStart, Subject::Reads, none, None),
        Event::Link(link) => {
            let input = OrderInput {
                link: Some(*link),
                ..none
            };
            visit(&mut expected, On::Link, Subject::Link, input, None);
        }
        Event::NamedPending(orders) => {
            for &(order_id, client_order_id) in orders {
                let input = OrderInput {
                    client_order_id: Some(client_order_id),
                    ..none
                };
                visit(
                    &mut expected,
                    On::Named,
                    Subject::Order(order_id),
                    input,
                    None,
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
                ..none
            };
            visit(
                &mut expected,
                On::CancelRefused,
                Subject::Order(*order_id),
                input,
                None,
            );
        }
        Event::LinkedCleanupMissed(orders) => {
            for order in orders {
                let input = OrderInput {
                    client_order_id: Some(order.client_order_id),
                    facts: order.facts,
                    cleanup_miss: Some(order.cause),
                    ..none
                };
                let subject = Subject::Order(order.order_id);
                visit(&mut expected, On::CleanupMissed, subject, input, None);
            }
        }
        Event::OrderReported { order_id, report } => {
            let input = OrderInput {
                report: Some(report),
                ..none
            };
            visit(
                &mut expected,
                On::Report,
                Subject::Order(*order_id),
                input,
                None,
            );
        }
        Event::OrderClosed(order_id) => {
            visit(
                &mut expected,
                On::Closed,
                Subject::Order(*order_id),
                none,
                None,
            );
        }
        Event::CancelConfirmed { order_id, facts } => {
            let input = OrderInput {
                facts: *facts,
                ..none
            };
            let subject = Subject::Order(*order_id);
            visit(&mut expected, On::CancelConfirmed, subject, input, None);
        }
        Event::CancelDue { order_id, facts } => {
            let input = OrderInput {
                facts: *facts,
                ..none
            };
            let subject = Subject::Order(*order_id);
            visit(&mut expected, On::CancelDue, subject, input, None);
        }
        Event::CancelFailed(order_id) => {
            visit(
                &mut expected,
                On::CancelNotSent,
                Subject::Order(*order_id),
                none,
                None,
            );
        }
        Event::ListsRead(reads) => {
            let judged = |machine: &UnconfirmedOrders, order_id| {
                machine
                    .entries
                    .get(&order_id)
                    .and_then(Entry::reads)
                    .is_some_and(|reads| reads.reading)
            };
            let ambiguous_rows = reads.iter().any(|read| {
                let entry = expected.entries.get(&read.order_id);
                judged(&expected, read.order_id)
                    && listing_decides(entry, read.facts)
                    && match ListedIs::of(&read.listing, read.facts) {
                        ListedIs::Unmodeled => true,
                        ListedIs::Ambiguous | ListedIs::Unsettled => {
                            entry.is_some_and(|entry| matches!(entry.kind, Kind::Unconfirmed(_)))
                        }
                        _ => false,
                    }
            });
            let reads_case = Case {
                ambiguous_rows,
                ..expected.case_with_orders(now)
            };

            for read in reads {
                let input = OrderInput {
                    facts: read.facts,
                    listing: Some(&read.listing),
                    ..none
                };
                let on = if judged(&expected, read.order_id) {
                    On::ListingJudged
                } else {
                    On::ListingUnjudged
                };
                visit(
                    &mut expected,
                    on,
                    Subject::Order(read.order_id),
                    input,
                    None,
                );
            }
            visit(
                &mut expected,
                On::ReadsResult,
                Subject::Reads,
                none,
                Some(reads_case),
            );
        }
        Event::ReadFailed(error) => {
            let input = OrderInput {
                message: Some(error),
                ..none
            };
            visit(&mut expected, On::ReadsFailure, Subject::Reads, input, None);
        }
        Event::Tick => {
            visit(&mut expected, On::LinkTick, Subject::Link, none, None);
            let reads_case = expected.case_with_orders(now);

            for order_id in sorted_order_ids(&expected) {
                visit(
                    &mut expected,
                    On::OrderTick,
                    Subject::Order(order_id),
                    none,
                    None,
                );
            }
            visit(
                &mut expected,
                On::ReadsTick,
                Subject::Reads,
                none,
                Some(reads_case),
            );
        }
    }
    (expected, visits)
}

fn sorted_order_ids(machine: &UnconfirmedOrders) -> Vec<i32> {
    let mut order_ids: Vec<_> = machine.entries.keys().copied().collect();
    order_ids.sort_unstable();
    order_ids
}

// Steps one subject of `walk`: the one row of `on` that holds in `case`, or in the subject's case
// as `expected` stands, its changes replayed, and, for a row that restarts the orders, each order
// stepped on the link change
#[expect(
    clippy::too_many_arguments,
    reason = "the walk's state, the subject, and the event it steps"
)]
fn visit_subject(
    expected: &mut UnconfirmedOrders,
    visits: &mut Vec<Visit>,
    on: On,
    subject: Subject,
    input: OrderInput<'_>,
    case: Option<Case<'_>>,
    event: &Event,
    now: tokio::time::Instant,
    label: &dyn Fn() -> String,
) {
    let case = case.unwrap_or_else(|| match subject {
        Subject::Link | Subject::Reads => Case {
            link_in: input.link,
            message: input.message,
            ..expected.case_with_orders(now)
        },
        Subject::Order(order_id) => expected.order_case(order_id, input, now),
    });
    let matched: Vec<_> = TRANSITIONS
        .iter()
        .filter(|row| row.matches(on, &case))
        .collect();
    let [row] = matched.as_slice() else {
        panic!(
            "rows {:?} match {subject:?} on {on:?} in {}",
            matched.iter().map(|row| row.name).collect::<Vec<_>>(),
            label()
        );
    };
    let entry = match subject {
        Subject::Order(order_id) => expected.entries.get(&order_id).copied(),
        Subject::Link | Subject::Reads => None,
    };
    visits.push(Visit {
        subject,
        row,
        entry,
    });

    for change in row.next {
        replay(expected, *change, subject, event, now);
    }

    if row.next.contains(&Change::RestartOrders) {
        for order_id in sorted_order_ids(expected) {
            let input = OrderInput::default();
            let subject = Subject::Order(order_id);
            visit_subject(
                expected,
                visits,
                On::LinkChange,
                subject,
                input,
                None,
                event,
                now,
                label,
            );
        }
    }
}

// Steps `machine` with `event` and checks the step against `walk`: the actions are the visited
// rows' actions by value, in order, and the state afterwards is the state `walk` replayed.
// Returns the rows applied
fn check(
    machine: &UnconfirmedOrders,
    event: &Event,
    now: tokio::time::Instant,
    label: &dyn Fn() -> String,
) -> Vec<&'static str> {
    let mut stepped = machine.clone();
    let actions = stepped.step(event.clone(), now);
    let (expected, visits) = walk(machine, event, now, label);
    let stepper = stepper(event);
    assert!(
        actions.iter().all(|action| stepper.performs(action)),
        "{stepper:?} cannot perform {actions:?} in {}",
        label()
    );

    // The order tracker steps a report or a close, and the status handler a confirmed cancel,
    // without waking the task
    if matches!(
        event,
        Event::OrderReported { .. } | Event::OrderClosed(_) | Event::CancelConfirmed { .. }
    ) {
        let earlier = match (machine.next_wake(), stepped.next_wake()) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(before), Some(after)) => after < before,
        };
        assert!(!earlier, "the next wake-up came forward in {}", label());
    }
    let mut rest = actions.as_slice();

    for visit in &visits {
        let row = visit.row;
        assert!(
            rest.len() >= row.actions.len(),
            "actions of {} in {}: {actions:?}",
            row.name,
            label()
        );
        let (own, after) = rest.split_at(row.actions.len());

        for (action, row_action) in own.iter().zip(row.actions) {
            assert!(
                action_holds(action, *row_action, row, visit.subject, visit.entry, event),
                "{action:?} for {row_action:?} of {} in {}",
                row.name,
                label()
            );
        }
        rest = after;
    }
    assert!(
        rest.is_empty(),
        "actions no row returned in {}: {rest:?}",
        label()
    );
    assert_eq!(
        (stepped.link, stepped.link_warned),
        (expected.link, expected.link_warned),
        "link after {}",
        label()
    );
    assert_eq!(
        stepped.entries,
        expected.entries,
        "orders after {}",
        label()
    );
    assert_eq!(
        (
            stepped.read_in_flight,
            stepped.not_before,
            stepped.retry_delay,
            stepped.reads_failing
        ),
        (
            expected.read_in_flight,
            expected.not_before,
            expected.retry_delay,
            expected.reads_failing
        ),
        "reads after {}",
        label()
    );
    visits.iter().map(|visit| visit.row.name).collect()
}

// The link rows each case cannot apply, as each needs another of `all_links`: up, lost, lost and
// warned, unknown, and unmodeled
const ROWS_NEEDING_ANOTHER_LINK: [&[&str]; 5] = [
    &[
        "LinkTickLostTooLong",
        "LinkTickLostTooLongNoneWaiting",
        "OrderCancelDueHeld",
    ],
    &["OrderCancelDue"],
    &[
        "LinkTickLostTooLong",
        "LinkTickLostTooLongNoneWaiting",
        "OrderCancelDue",
    ],
    &[
        "LinkTickLostTooLong",
        "LinkTickLostTooLongNoneWaiting",
        "OrderCancelDueHeld",
    ],
    &[
        "LinkTickLostTooLong",
        "LinkTickLostTooLongNoneWaiting",
        "OrderCancelDueHeld",
    ],
];

// Every row applies under some link: no row needs another link in every case
#[rstest]
fn test_every_row_applies_under_some_link() {
    let everywhere: Vec<_> = TRANSITIONS
        .iter()
        .map(|row| row.name)
        .filter(|name| {
            ROWS_NEEDING_ANOTHER_LINK
                .iter()
                .all(|rows| rows.contains(name))
        })
        .collect();
    assert_eq!(everywhere, Vec::<&str>::new());
}

// The specification covers every combination of state and event the machine can meet, and the
// code does what the table says for each, one link state per case so the cases run in parallel:
// one order in every kind, phase, read base, limit, and class of cancel count, under every read
// state, with every event about it; then two orders with the link and read events. Every row
// that the link state allows applies somewhere
#[rstest]
#[case::up(0)]
#[case::lost(1)]
#[case::lost_warned(2)]
#[case::unknown(3)]
#[case::unmodeled(4)]
fn test_transitions_hold_for_every_state_and_event(#[case] link_index: usize) {
    let start = tokio::time::Instant::now();
    let (link, link_warned) = all_links(start)[link_index];
    let at = |secs: u64| start + Duration::from_secs(secs);
    let (order_id, client_order_id) = id(55);
    let entries: Vec<_> = std::iter::once(None)
        .chain(all_entries(start, client_order_id).into_iter().map(Some))
        .collect();
    let events: Vec<_> = link_and_read_events(start)
        .into_iter()
        .chain(order_events())
        .collect();
    let mut applied = ahash::AHashSet::new();
    let mut combinations = 0_usize;

    for (read_in_flight, not_before, retry_delay, reads_failing) in all_reads(start) {
        for entry in &entries {
            let machine = UnconfirmedOrders {
                link,
                link_warned,
                entries: entry.iter().map(|entry| (order_id, *entry)).collect(),
                read_in_flight,
                not_before,
                retry_delay,
                reads_failing,
            };

            for (secs, event) in &events {
                let label = || {
                    format!(
                        "{link:?}/{link_warned} reads {read_in_flight}/{not_before:?}/{retry_delay:?} {entry:?} at {secs} s: {event:?}"
                    )
                };
                applied.extend(check(&machine, event, at(*secs), &label));
                combinations += 1;
            }
        }
    }

    let other = ClientOrderId::from("O-57");
    let pairs: Vec<_> = all_entries(start, other).into_iter().step_by(7).collect();
    let two_order_events: Vec<_> = link_and_read_events(start)
        .into_iter()
        .chain(
            [Listing::Absent, working(0.0), Listing::Ambiguous]
                .into_iter()
                .map(|listing| {
                    (
                        5,
                        Event::ListsRead(vec![
                            OrderRead {
                                order_id,
                                listing: Listing::Absent,
                                facts: OrderFacts::default(),
                            },
                            OrderRead {
                                order_id: 57,
                                listing,
                                facts: OrderFacts::default(),
                            },
                        ]),
                    )
                }),
        )
        .collect();

    for (read_in_flight, not_before, retry_delay, reads_failing) in all_reads(start) {
        for first in all_entries(start, client_order_id).into_iter().step_by(5) {
            for second in &pairs {
                let machine = UnconfirmedOrders {
                    link,
                    link_warned,
                    entries: [(order_id, first), (57, *second)].into_iter().collect(),
                    read_in_flight,
                    not_before,
                    retry_delay,
                    reads_failing,
                };

                for (secs, event) in &two_order_events {
                    let label = || {
                        format!(
                            "{link:?}/{link_warned} reads {read_in_flight}/{not_before:?}/{retry_delay:?} {first:?} and {second:?} at {secs} s: {event:?}"
                        )
                    };
                    applied.extend(check(&machine, event, at(*secs), &label));
                    combinations += 1;
                }
            }
        }
    }

    let never: Vec<_> = TRANSITIONS
        .iter()
        .map(|row| row.name)
        .filter(|name| !applied.contains(name))
        .collect();
    assert_eq!(
        never, ROWS_NEEDING_ANOTHER_LINK[link_index],
        "rows no combination under {link:?}/{link_warned} applies"
    );
    assert_eq!(combinations, 1_331_552, "combinations enumerated");
}

// Every row has a unique name and rests on at least one basis; a fact names a wire-fact heading
// or a live probe, and a library basis a section of rust-ibapi's state machines page
#[rstest]
fn test_transitions_rest_on_evidence() {
    let mut names = ahash::AHashSet::new();

    for row in TRANSITIONS {
        assert!(names.insert(row.name), "two rows named {}", row.name);
        assert!(!row.evidence.is_empty(), "{} has no evidence", row.name);

        for basis in row.evidence {
            match basis {
                Basis::Fact(fact) => assert!(
                    [
                        "orders.md: ",
                        "protocol.md: ",
                        "architecture.md: ",
                        "live 2026-11-28 ",
                        "live 2026-11-29 "
                    ]
                    .iter()
                    .any(|prefix| fact.starts_with(prefix)),
                    "fact of {}: {fact}",
                    row.name
                ),
                Basis::Library(section) => assert!(
                    section.starts_with("state-machines.md: "),
                    "library section of {}: {section}",
                    row.name
                ),
                Basis::Policy(_)
                | Basis::Adapter(_)
                | Basis::Assumed(_)
                | Basis::NotReachable(_) => {}
            }
        }
    }
}

// The module doc lists each probe of an assumed basis once, and nothing else
#[rstest]
fn test_assumed_rows_are_listed_as_not_yet_confirmed() {
    let source = include_str!("../unconfirmed_orders.rs");
    let doc: Vec<_> = source
        .lines()
        .filter_map(|line| line.strip_prefix("//!"))
        .map(str::trim_start)
        .skip_while(|line| !line.starts_with("Behavior not yet confirmed live"))
        .skip(1)
        .take_while(|line| !line.starts_with('#'))
        .collect();
    let mut listed: Vec<String> = Vec::new();

    for line in doc {
        let line = line.replace('`', "");
        if let Some(item) = line.strip_prefix("- ") {
            listed.push(item.to_string());
        } else if let Some(last) = listed.last_mut().filter(|_| !line.is_empty()) {
            last.push(' ');
            last.push_str(&line);
        }
    }
    let mut probes: Vec<String> = TRANSITIONS
        .iter()
        .flat_map(|row| row.evidence)
        .filter_map(|basis| match basis {
            Basis::Assumed(probe) => Some(probe.replace('`', "")),
            Basis::Fact(_)
            | Basis::Library(_)
            | Basis::Policy(_)
            | Basis::Adapter(_)
            | Basis::NotReachable(_) => None,
        })
        .collect();
    probes.sort();
    probes.dedup();
    listed.sort();
    assert_eq!(listed, probes);
}

// The part of the story of an order a row tells, with the paragraph that opens it
fn section(row: &Transition) -> (&'static str, &'static str) {
    const ENTRY: (&str, &str) = (
        "Entry: how an order enters",
        "An order enters the machine when it is named pending creation (notice 1104 names it, a \
         notice that could have named it was lost or cannot be read, or order recovery finds it \
         in no list), when its cleanup cancel is not sent, or when TWS answers a cancel of it with \
         10147. Its reads start at once while the link is up, at the end of the window while the \
         link is unknown, and at the restore while \
         the link is lost.",
    );
    const ANSWERS: (&str, &str) = (
        "Cancels and their answers",
        "TWS's answers to a cancel, and a cancel the machine asked for that was not sent. The \
         strategy's own cancel takes its answer first; the machine keeps the answers to its cleanup \
         cancels from the strategy.",
    );

    match row.on {
        On::Named | On::CleanupMissed => ENTRY,
        On::CancelRefused
            if row
                .next
                .iter()
                .any(|change| matches!(change, Change::Enter(_))) =>
        {
            ENTRY
        }
        On::CancelRefused | On::CancelDue | On::CancelNotSent => ANSWERS,
        On::Link
        | On::LinkTick
        | On::LinkChange
        | On::OrderTick
        | On::SessionStart
        | On::ReadsTick => (
            "Waiting: the link, ticks, and reads that fall due",
            "TWS's link to IB, as ibapi's link state reports it, decides when reads count. A new \
             link, transport session, or epoch, or a new execution session, restarts every order's \
             reads, and a tick starts a read when one falls due, or gives an order up when its next \
             read would fall past its limit.",
        ),
        On::ListingUnjudged | On::ListingJudged | On::ReadsResult | On::ReadsFailure => (
            "Read: what a read decides",
            "A read judges the orders it was started for. Each row it returns forgets the order, \
             rejects it, cancels it, or reads it again; then the read itself is done, delayed, or \
             failed.",
        ),
        On::Report | On::CancelConfirmed | On::Closed => (
            "Exit: how an order leaves",
            "An order leaves when IB reports on it, confirms a cancel of it, or closes elsewhere.",
        ),
    }
}

fn on_words(on: On) -> &'static str {
    match on {
        On::Named => "the order is named pending creation",
        On::CleanupMissed => "its cleanup cancel was not sent",
        On::CancelRefused => "TWS refuses a cancel of it",
        On::Link => "ibapi link state on notices, at connect, or before each task step",
        On::SessionStart => "the execution session starts",
        On::LinkTick => "tick, for the link",
        On::LinkChange => "a link change restarts the orders",
        On::OrderTick => "tick, for the order",
        On::ReadsTick => "tick, for the reads",
        On::ListingUnjudged => "its row in a read not started for it",
        On::ListingJudged => "its row in a read started for it",
        On::ReadsResult => "the read's result",
        On::ReadsFailure => "the read fails",
        On::CancelDue => "its cleanup cancel is about to be sent",
        On::CancelNotSent => "a cancel the machine asked for was not sent",
        On::Report => "a status, open order, or execution of it",
        On::CancelConfirmed => "IB confirms a cancel of it",
        On::Closed => "it closes elsewhere",
    }
}

// The words of a list condition: "<subject> a, b, or c"
fn any_of(subject: &str, words: &[&str]) -> String {
    let list = match words {
        [] => String::new(),
        [one] => (*one).to_string(),
        [first, second] => format!("{first} or {second}"),
        [rest @ .., last] => format!("{}, or {last}", rest.join(", ")),
    };
    format!("{subject} {list}")
}

fn when_words(when: When) -> String {
    let either = |value: bool, yes: &str, no: &str| if value { yes } else { no }.to_string();

    match when {
        When::Link(any) => any_of(
            "link",
            &any.iter()
                .map(|is| match is {
                    LinkIs::Up => "up",
                    LinkIs::Lost => "lost",
                    LinkIs::Unknown => "unknown",
                    LinkIs::Unmodeled => "in a state ibapi added",
                })
                .collect::<Vec<_>>(),
        ),
        When::LinkChanged(value) => either(
            value,
            "a link, session, or epoch other than the one held",
            "the link, session, and epoch held",
        ),
        When::LostTooLong(value) => either(
            value,
            "link lost over 10 minutes, not warned",
            "not lost over 10 minutes unwarned",
        ),
        When::OrdersAwaitRestore(value) => either(
            value,
            "some order awaits the restore",
            "no order awaits the restore",
        ),
        When::ReadInFlight(value) => either(value, "a read in flight", "no read in flight"),
        When::ReadsDelayed(value) => either(value, "reads delayed", "reads not delayed"),
        When::ReadsFailing(value) => either(value, "reads failing", "reads not failing"),
        When::OrdersDue(value) => either(value, "some order's read due", "no order's read due"),
        When::AmbiguousRows(value) => either(
            value,
            "a row it decides is ambiguous or unmodeled",
            "every row it decides is settled",
        ),
        When::Entry(any) => any_of(
            "entry",
            &any.iter()
                .map(|is| match is {
                    EntryIs::None => "none",
                    EntryIs::Unconfirmed => "unconfirmed",
                    EntryIs::Linked => "linked",
                })
                .collect::<Vec<_>>(),
        ),
        When::Phase(any) => any_of(
            "phase",
            &any.iter()
                .map(|is| match is {
                    PhaseIs::AwaitingRestore => "awaiting restore",
                    PhaseIs::AwaitingRead => "awaiting read",
                    PhaseIs::AbsentOnce => "absent once",
                    PhaseIs::CancelSent => "cancel sent",
                    PhaseIs::ListedApiPending => "listed ApiPending",
                    PhaseIs::GaveUp => "gave up",
                })
                .collect::<Vec<_>>(),
        ),
        When::AbsentLastRead(value) => either(
            value,
            "absent from its last read",
            "not absent from its last read",
        ),
        When::ListingDecides(value) => either(
            value,
            "linked, or unconfirmed with nothing accepted or filled since",
            "unconfirmed, and Nautilus accepted or filled it since",
        ),
        When::LinkedNotFound(value) => either(
            value,
            "a cancel of it drew 10147",
            "no cancel of it drew 10147",
        ),
        When::LinkedTransmitted(value) => either(
            value,
            "IB listed it working or reported on it",
            "IB never listed it working or reported on it",
        ),
        When::LinkedCancelsAtCap(value) => {
            either(value, "3 cancels sent", "fewer than 3 cancels sent")
        }
        When::Accepted(value) => either(value, "accepted", "not accepted"),
        When::AcceptedOrFilled(value) => {
            either(value, "accepted or filled", "neither accepted nor filled")
        }
        When::StrategyCancel(value) => either(
            value,
            "strategy cancel pending",
            "no strategy cancel pending",
        ),
        When::CleanupCancel(value) => {
            either(value, "cleanup cancel pending", "no cleanup cancel pending")
        }
        When::Reported(any) => any_of(
            "reported",
            &any.iter()
                .map(|is| match is {
                    ReportIs::ApiPending => "ApiPending",
                    ReportIs::Unmodeled => "with an unmodeled status",
                    ReportIs::CancelStatus => "by a Cancelled status",
                    ReportIs::CanceledOpenOrder => "by a Cancelled open order",
                    ReportIs::Other => "otherwise",
                })
                .collect::<Vec<_>>(),
        ),
        When::Reply(any) => any_of(
            "reply",
            &any.iter()
                .map(|is| match is {
                    ReplyIs::NotFound => "not found (10147)",
                    ReplyIs::InState => "in a state (10148)",
                    ReplyIs::Inconclusive => "inconclusive (161)",
                    ReplyIs::Unmodeled => "one ibapi added",
                    ReplyIs::Other => "another",
                })
                .collect::<Vec<_>>(),
        ),
        When::Listed(any) => any
            .iter()
            .map(|is| match is {
                ListedIs::Absent => "listed nowhere",
                ListedIs::Ambiguous => "IB's lists match it only ambiguously",
                ListedIs::Unmodeled => "listed with an unmodeled status",
                ListedIs::ApiPending => "listed ApiPending",
                ListedIs::Unsettled => "listed, its working status not shown to work",
                ListedIs::Working => "listed working",
                ListedIs::Filled => "listed filled",
                ListedIs::Rejected => "listed rejected",
                ListedIs::Canceled => "listed canceled",
            })
            .collect::<Vec<_>>()
            .join(", or "),
        When::Due(any) => any
            .iter()
            .map(|is| match is {
                DueIs::NotDue => "its next read not due".to_string(),
                DueIs::WithinLimit => "its next read due".to_string(),
                DueIs::PastLimit => format!(
                    "its next read falls over {} minutes after its reads began (READ_LIMIT)",
                    READ_LIMIT.as_secs() / 60
                ),
            })
            .collect::<Vec<_>>()
            .join(", or "),
    }
}

// When reads that start now begin counting
const READS_START: &str = "now, at the window's end, or at the restore if the link is lost";

fn change_words(change: Change) -> String {
    let words = match change {
        Change::TakeLink => "take the link, not warned",
        Change::LinkWarned => "link warned",
        Change::RestartOrders => "discard the read, then restart every order",
        Change::ReadStarted => "read in flight",
        Change::ReadDone => "read done",
        Change::ReadsDelayed => "reads delayed, the delay doubled",
        Change::ReadsCleared => "no order judged",
        Change::ReadsFailing => "reads failing",
        Change::Forget => "forget it",
        Change::Enter(new) => {
            let kind = match new {
                NewEntry::Unconfirmed(UnconfirmedReason::NamedPending) => {
                    "unconfirmed (pending creation)"
                }
                NewEntry::Unconfirmed(UnconfirmedReason::CancelNotFound) => "unconfirmed (10147)",
                NewEntry::Linked => "linked",
                NewEntry::LinkedNotFound => "linked, one cancel counted, not found",
            };
            return format!("track as {kind}; reads start {READS_START}");
        }
        Change::StartReads => "reads start again, new limit",
        Change::StartReadsKeepingLimit => "reads start again, same limit",
        Change::ToAwaitingRestore => "await the restore",
        Change::ToAbsentOnce => "absent once",
        Change::ToListedApiPending => "listed ApiPending, same limit",
        Change::ToGaveUp => "give up",
        Change::CountCancelSent => "cancel sent, counted",
        Change::UncountUnsentCancel => "awaiting read, cancel uncounted",
        Change::UncountCancel => "cancel uncounted",
        Change::MarkReading => "judged by the next read",
        Change::UnmarkReading => "not judged",
        Change::SetReason(UnconfirmedReason::NamedPending) => "reason pending creation",
        Change::SetReason(UnconfirmedReason::CancelNotFound) => "reason 10147",
        Change::MarkNotFound => "not found",
        Change::MarkTransmitted => "transmitted",
        Change::CancelsAtLeastOne => "at least one cancel counted",
    };
    words.to_string()
}

fn say_words(say: Say) -> &'static str {
    match say {
        Say::LinkChanged => "link changed",
        Say::LinkLostTooLong => "link lost too long",
        Say::ReadsFailing => "reads failing",
        Say::Cancelling => "cancelling",
        Say::FilledUnconfirmed | Say::FilledLinked => "filled",
        Say::HandedOver => "handed over",
        Say::GaveUp => "gave up",
        Say::GaveUpApiPending => "gave up, still ApiPending",
        Say::Exhausted => "unresolved after 3 cancels",
        Say::ReportedNotFound => "reported, yet not found",
    }
}

fn do_words(action: Do) -> String {
    match action {
        Do::ReadOrderLists => "read IB's order lists".to_string(),
        Do::SendCancel => "send a cancel, once checked just before".to_string(),
        Do::CancelNow => "write the cancel now".to_string(),
        Do::RunPresenceCheck => "run the presence check".to_string(),
        Do::Reject(Why::EntryReason) => "reject, with the reason of its entry".to_string(),
        Do::Reject(Why::HeldDiscarded) => "reject as a held order discarded".to_string(),
        Do::Reject(Why::LinkedNotFound) => "reject as no such order".to_string(),
        Do::Reject(Why::Listed) => "reject as listed".to_string(),
        Do::EmitCanceled => "cancel, with the listed permanent ID".to_string(),
        Do::EmitAcceptedThenCanceled => "accept if not yet, then cancel".to_string(),
        Do::EmitCancelRejected => "reject the strategy's cancel".to_string(),
        Do::MarkCleanupCancel => "mark the cleanup cancel".to_string(),
        Do::ClearCleanupMark => "clear the cleanup mark".to_string(),
        Do::Info(say) => format!("info: {}", say_words(say)),
        Do::Warn(say) => format!("warn: {}", say_words(say)),
        Do::Error(say) => format!("error: {}", say_words(say)),
        Do::SpecGap => "log a gap".to_string(),
    }
}

// A Markdown table padded as the repository's table check pads it
fn markdown_table(header: [&str; 6], rows: &[[String; 6]]) -> String {
    let mut widths = header.map(str::len);

    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.len());
        }
    }
    let line = |cells: [&str; 6]| {
        let padded: Vec<_> = cells
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!(" {cell:<width$} "))
            .collect();
        format!("|{}|\n", padded.join("|"))
    };
    let dashes = widths.map(|width| "-".repeat(width));
    let mut table = line(header);
    table.push_str(&line(dashes.each_ref().map(String::as_str)));

    for row in rows {
        table.push_str(&line(row.each_ref().map(String::as_str)));
    }
    table
}

// The terms the rendered table uses, each with its definition
const TRANSITIONS_TERMS: [(&str, &str); 8] = [
    (
        "Link",
        "ibapi's link state: TWS's link to IB (up, lost since a 1100 or 2110, or unknown since the \
         transport session began), the transport session, and the epoch of 1101s and 1102s. \
         ibapi applies each notice to it before delivering the notice.",
    ),
    (
        "Entry",
        "what the machine holds for the order: none, unconfirmed (named pending creation or \
         refused with 10147), or linked (of a linked list sent in part).",
    ),
    (
        "Reads start",
        "now while the link is up, SESSION_LINK_WAIT after it turned unknown while it is unknown, \
         and at the restore while it is lost, so an order that enters during an outage awaits the \
         restore.",
    ),
    (
        "Judged",
        "by a read started for the order; only its row in such a read decides the order.",
    ),
    (
        "Linked, or unconfirmed with nothing accepted or filled since",
        "the orders whose row decides them; IB's reports settle the others.",
    ),
    (
        "Limit",
        "reads must settle the order within a span of its limit base (READ_LIMIT). A new limit \
         counts from when the reads start; the same limit keeps the base.",
    ),
    (
        "Cleanup cancel and its mark",
        "the cancel the adapter sends to each sent order of a linked list sent in part, and the \
         mark on the tracked order that keeps TWS's answers to it from the strategy.",
    ),
    ("Strategy cancel", "the strategy's own cancel of the order."),
];

// Where an order's cleanup cancel starts, before the machine holds the order
const TRANSITIONS_BEFORE: &str = "when a linked order list is sent in part, \
     `cancel_failed_linked_orders` in `commands.rs` marks and sends a cleanup cancel for each \
     order sent. The order stays outside the machine unless that cancel misses its deadline or \
     fails to send (`OrderMissedNew`) or draws 10147 (`OrderRefusedCleanupNotFoundNew`); its \
     confirmation settles it either way (`OrderConfirmedHeld`).";

// `text` with each policy constant it names followed by the constant's value, in parentheses
// or, inside them, after a comma
fn with_values(text: &str) -> String {
    let value = |name: &str| match name {
        "SESSION_LINK_WAIT" => Some(format!("{} s", SESSION_LINK_WAIT.as_secs())),
        "FIRST_READ" => Some(format!("{} s", FIRST_READ.as_secs())),
        "SECOND_READ" => Some(format!("{} s", SECOND_READ.as_secs())),
        "READ_LIMIT" => Some(format!("{} s", READ_LIMIT.as_secs())),
        "READ_API_PENDING_DELAY_MAX" => Some(format!("{} s", READ_API_PENDING_DELAY_MAX.as_secs())),
        "LINK_LOST_WARNING" => Some(format!("{} s", LINK_LOST_WARNING.as_secs())),
        "READ_RETRY_DELAY" => Some(format!("{} s", READ_RETRY_DELAY.as_secs())),
        "READ_RETRY_DELAY_MAX" => Some(format!("{} s", READ_RETRY_DELAY_MAX.as_secs())),
        "LINKED_CANCEL_ATTEMPTS" => Some(LINKED_CANCEL_ATTEMPTS.to_string()),
        _ => None,
    };
    let mut words = String::new();
    let mut rest = text;

    while let Some(start) = rest.find(|c: char| c.is_ascii_uppercase()) {
        words.push_str(&rest[..start]);
        rest = &rest[start..];
        let end = rest
            .find(|c: char| !(c.is_ascii_uppercase() || c == '_'))
            .unwrap_or(rest.len());
        words.push_str(&rest[..end]);
        if let Some(value) = value(&rest[..end]) {
            if rest[end..].starts_with(')') {
                words.push_str(&format!(", {value}"));
            } else {
                words.push_str(&format!(" ({value})"));
            }
        }
        rest = &rest[end..];
    }
    words.push_str(rest);
    words
}

// `text` as lines of at most 100 characters, the first after `first` and the rest after `indent`
fn wrapped(text: &str, first: &str, indent: &str) -> String {
    let mut lines = vec![first.to_string()];
    let mut fresh = first.is_empty();

    for word in text.split(' ') {
        let line = lines.last_mut().expect("a first line");
        if fresh {
            line.push_str(word);
        } else if line.len() + 1 + word.len() > 100 {
            lines.push(format!("{indent}{word}"));
        } else {
            line.push(' ');
            line.push_str(word);
        }
        fresh = false;
    }
    lines.join("\n") + "\n"
}

// The 1-based key of `text` in `notes`, added when new
fn note_key(notes: &mut Vec<&'static str>, text: &'static str) -> usize {
    match notes.iter().position(|note| *note == text) {
        Some(index) => index + 1,
        None => {
            notes.push(text);
            notes.len()
        }
    }
}

// The transitions table in plain words: the terms, one Markdown table per part of the story in
// table order, then the facts and probes the rows' bases refer to by key
fn render_transitions() -> String {
    let mut text = String::from("# Interactive Brokers unconfirmed order transitions\n\n");
    text.push_str(&wrapped(
        "The rows of `TRANSITIONS` in [`unconfirmed_orders.rs`](../unconfirmed_orders.rs) in plain \
         words and in table order, which follows an order from entry to exit. For each subject an \
         event reaches, exactly one row of that event holds. The test \
         `test_transitions_render_as_committed` generates this file and fails when it differs: \
         change the table, run the test, and copy the rendering it writes over this file.",
        "",
        "",
    ));
    text.push_str("\n**Terms**:\n\n");

    for (term, definition) in TRANSITIONS_TERMS {
        text.push_str(&wrapped(
            &with_values(definition),
            &format!("- **{term}**:"),
            "  ",
        ));
    }
    text.push('\n');
    text.push_str(&wrapped(TRANSITIONS_BEFORE, "**Before the machine**:", ""));
    text.push('\n');
    text.push_str(&wrapped(
        "In three paper TWS cuts on 2026-12-04, TWS listed new orders as PendingSubmit with no \
         fills and later sent Submitted before 1102. None entered the unconfirmed-order machine. \
         See [unacknowledged listings during a cut](../order_meaning/MEANINGS.md#unacknowledged-listings-during-a-cut).",
        "",
        "",
    ));
    // Facts, policies, adapter code, gap reasons, probes, and library sections, each kind keyed by
    // its letter
    let mut notes: [Vec<&'static str>; 6] = Default::default();
    let mut sections: Vec<&str> = Vec::new();
    let mut rows: Vec<[String; 6]> = Vec::new();
    let header = ["Row", "Event", "When", "Next", "Actions", "Basis"];
    let words = |items: Vec<String>, none: &str| {
        if items.is_empty() {
            none.to_string()
        } else {
            with_values(&items.join("; "))
        }
    };

    for row in TRANSITIONS {
        let (title, opening) = section(row);
        if sections.last() != Some(&title) {
            assert!(
                !sections.contains(&title),
                "rows of {title} are not together, at {}",
                row.name
            );

            if !rows.is_empty() {
                text.push_str(&markdown_table(header, &rows));
                rows.clear();
            }
            text.push_str(&format!("\n## {title}\n\n"));
            text.push_str(&wrapped(opening, "", ""));
            text.push('\n');
            sections.push(title);
        }
        let basis = row
            .evidence
            .iter()
            .map(|basis| match basis {
                Basis::Fact(fact) => format!("fact [F{}](#facts)", note_key(&mut notes[0], fact)),
                Basis::Library(section) => {
                    format!("library [L{}](#library)", note_key(&mut notes[5], section))
                }
                Basis::Policy(policy) => {
                    format!("policy [C{}](#policies)", note_key(&mut notes[1], policy))
                }
                Basis::Adapter(code) => {
                    format!(
                        "adapter [A{}](#adapter-code)",
                        note_key(&mut notes[2], code)
                    )
                }
                Basis::NotReachable(reason) => format!(
                    "not reachable [U{}](#not-reachable)",
                    note_key(&mut notes[3], reason)
                ),
                Basis::Assumed(probe) => format!(
                    "assumed until probe [P{}](#probes-not-yet-run)",
                    note_key(&mut notes[4], probe)
                ),
            })
            .collect();
        let cells = [
            format!("`{}`", row.name),
            on_words(row.on).to_string(),
            words(
                row.when.iter().map(|when| when_words(*when)).collect(),
                "always",
            ),
            words(
                row.next
                    .iter()
                    .map(|change| change_words(*change))
                    .collect(),
                "unchanged",
            ),
            words(
                row.actions.iter().map(|action| do_words(*action)).collect(),
                "none",
            ),
            words(basis, ""),
        ];
        assert!(
            cells
                .iter()
                .all(|cell| !cell.contains('|') && cell.is_ascii()),
            "{} renders a pipe or a non-ASCII character",
            row.name
        );
        rows.push(cells);
    }
    text.push_str(&markdown_table(header, &rows));
    let lists = [
        (
            "Facts",
            "F",
            "What the wire showed, by rust-ibapi wire-fact heading or live probe.",
        ),
        (
            "Policies",
            "C",
            "Values and choices of this adapter, not facts about IB.",
        ),
        ("Adapter code", "A", "Adapter code a row depends on."),
        (
            "Not reachable",
            "U",
            "Why no current caller reaches a gap row.",
        ),
        (
            "Probes not yet run",
            "P",
            "Each assumed row holds until its probe runs; the module doc lists the same probes.",
        ),
        (
            "Library",
            "L",
            "What rust-ibapi does, by section of its state machines page, whose tables hold the \
             evidence.",
        ),
    ];

    for ((heading, letter, opening), notes) in lists.into_iter().zip(&notes) {
        text.push_str(&format!("\n## {heading}\n\n"));
        text.push_str(&wrapped(opening, "", ""));
        text.push('\n');

        for (index, note) in notes.iter().enumerate() {
            let note = if letter == "L" {
                library_note(note)
            } else {
                with_values(note)
            };
            text.push_str(&wrapped(
                &note,
                &format!("- **{letter}{}**:", index + 1),
                "  ",
            ));
        }
    }
    text
}

// A library basis with its section linked on rust-ibapi's state machines page at the pinned
// commit
fn library_note(note: &str) -> String {
    const PAGE: &str = "https://github.com/wboayue/rust-ibapi/blob/9a615b5b11de761882fcf5c7ab695d08b6fe7d65/docs/state-machines.md";
    let (section, what) = note
        .strip_prefix("state-machines.md: ")
        .and_then(|rest| rest.split_once(": "))
        .unwrap_or_else(|| panic!("a library basis names its section: {note}"));
    let anchor = section.to_lowercase().replace(' ', "-");
    format!("[state-machines.md: {section}]({PAGE}#{anchor}): {what}")
}

// The committed rendering of the table matches the table; on a difference the test writes the
// rendering to the temporary directory for the change to copy
#[rstest]
fn test_transitions_render_as_committed() {
    let rendered = render_transitions();

    if rendered != include_str!("TRANSITIONS.md") {
        let path = std::env::temp_dir().join("interactive-brokers-unconfirmed-TRANSITIONS.md");
        std::fs::write(&path, &rendered).unwrap();
        panic!(
            "TRANSITIONS.md differs from TRANSITIONS; the rendering is at {}",
            path.display()
        );
    }
}

// The state as `summary` writes it, then `inflight` while a read is in flight, `delay@<secs>`
// while reads are delayed, `retry<secs>` when the retry delay is not the first, and `failing`
// while reads are failing
fn describe(machine: &UnconfirmedOrders, start: tokio::time::Instant) -> String {
    let mut text = summary(machine, start);

    if machine.read_in_flight {
        text.push_str(" inflight");
    }

    if let Some(not_before) = machine.not_before {
        text.push_str(&format!(
            " delay@{}",
            not_before.duration_since(start).as_secs()
        ));
    }

    if machine.retry_delay != READ_RETRY_DELAY {
        text.push_str(&format!(" retry{}", machine.retry_delay.as_secs()));
    }

    if machine.reads_failing {
        text.push_str(" failing");
    }
    text
}

// Reads a state `describe` writes
fn parse_state(text: &str, start: tokio::time::Instant) -> UnconfirmedOrders {
    let at = |secs: &str| start + Duration::from_secs(secs.parse().unwrap());
    let mut tokens = text.split(' ');
    let (link, counters) = tokens
        .next()
        .map(|link| link.split_once('#').unwrap_or((link, "0.0")))
        .unwrap();
    let (session, epoch) = counters.split_once('.').unwrap();
    let (session, epoch) = (session.parse().unwrap(), epoch.parse().unwrap());
    let mut link_warned = false;
    let tws = match link {
        "Up" => Tws::Up,
        "Unmodeled" => Tws::Unmodeled,
        link if link.starts_with("Lost(") => {
            let inner = link.trim_start_matches("Lost(").trim_end_matches(')');
            let (since, warned) = inner
                .split_once(',')
                .map_or((inner, false), |(since, _)| (since, true));
            link_warned = warned;
            Tws::Lost {
                since: at(since).into_std(),
            }
        }
        link => Tws::Unknown {
            since: at(link.trim_start_matches("Unknown(").trim_end_matches(')')).into_std(),
        },
    };
    let mut machine = UnconfirmedOrders {
        link: Link {
            tws,
            session,
            epoch,
        },
        link_warned,
        ..UnconfirmedOrders::default()
    };

    for token in tokens {
        if token == "inflight" {
            machine.read_in_flight = true;
        } else if token == "failing" {
            machine.reads_failing = true;
        } else if let Some(secs) = token.strip_prefix("delay@") {
            machine.not_before = Some(at(secs));
        } else if let Some(secs) = token.strip_prefix("retry") {
            machine.retry_delay = Duration::from_secs(secs.parse().unwrap());
        } else {
            let (order_id, rest) = token.split_once(':').unwrap();
            let order_id: i32 = order_id.parse().unwrap();
            let (kind, phase) = rest.rsplit_once('/').unwrap_or((rest, ""));
            // A phase with a limit base holds a second `/`
            let (kind, phase) = if kind.contains('@') {
                let (kind, base) = kind.rsplit_once('/').unwrap();
                (kind, format!("{base}/{phase}"))
            } else {
                (kind, phase.to_string())
            };
            let kind = match kind {
                "U:named" => Kind::Unconfirmed(UnconfirmedReason::NamedPending),
                "U:10147" => Kind::Unconfirmed(UnconfirmedReason::CancelNotFound),
                linked => {
                    let flags = linked.trim_start_matches('L');
                    let digits: String = flags.chars().take_while(char::is_ascii_digit).collect();
                    let flags = &flags[digits.len()..];
                    Kind::Linked {
                        cancels: digits.parse().unwrap(),
                        not_found: flags.contains("nf"),
                        transmitted: flags.ends_with('t'),
                    }
                }
            };
            let phase = match phase.as_str() {
                "restore" => Phase::AwaitingRestore,
                "gaveup" => Phase::GaveUp,
                phase => {
                    let (name, times) = phase.split_once('@').unwrap();
                    let reading = times.ends_with('*');
                    let times = times.trim_end_matches('*');
                    let (base, limit_base) = times.split_once('/').unwrap_or((times, times));
                    let reads = Reads {
                        base: at(base),
                        limit_base: at(limit_base),
                        reading,
                    };

                    match name {
                        "read" => Phase::AwaitingRead(reads),
                        "absent1" => Phase::AbsentOnce(reads),
                        "sent" => Phase::CancelSent(reads),
                        "api" => Phase::ListedApiPending(reads),
                        name => panic!("phase {name}"),
                    }
                }
            };
            machine.entries.insert(
                order_id,
                Entry {
                    client_order_id: id(order_id).1,
                    kind,
                    phase,
                },
            );
        }
    }
    assert_eq!(describe(&machine, start), text, "state text round trip");
    machine
}

// A spec gap whose event names `row`, for an example's actions
fn gap(row: &str) -> Action {
    Action::Log(Log::SpecGap {
        state: String::new(),
        event: format!("row {row}"),
    })
}

fn same_action(actual: &Action, expected: &Action) -> bool {
    match (actual, expected) {
        (
            Action::Log(Log::SpecGap { event, .. }),
            Action::Log(Log::SpecGap { event: needle, .. }),
        ) => event.contains(needle.as_str()),
        _ => actual == expected,
    }
}

fn read_facts(order_id: i32, listing: Listing, facts: OrderFacts) -> Event {
    Event::ListsRead(vec![OrderRead {
        order_id,
        listing,
        facts,
    }])
}

fn timed_out_with(order_id: i32, facts: OrderFacts) -> Event {
    Event::LinkedCleanupMissed(vec![CleanupMiss {
        order_id,
        client_order_id: id(order_id).1,
        facts,
        cause: CleanupMissCause::TimedOut,
    }])
}

fn refused_rejected(order_id: i32, code: i32) -> Action {
    Action::Effect(Effect::EmitCancelRejected {
        order_id,
        reason: format!("refused {code}"),
    })
}

const ABSENT_HELD: &str = "lists it nowhere, as it does a held order";
const GAVE_UP: &str = "Gave up checking IB order O-55 (IB order ID 55): its next read would fall more than 600 s after its check began; it is left as it is until the link changes, a 1104 names it, or TWS answers a strategy cancel of it with 10147";
const EXHAUSTED_ABSENT: &str = "Order O-55 (IB order ID 55) of a linked list sent in part stays unresolved after 3 cancels: IB lists it nowhere, as it does a held order; resolve it at IB";
const EXHAUSTED_WORKING: &str = "Order O-55 (IB order ID 55) of a linked list sent in part stays unresolved after 3 cancels: IB lists it working; resolve it at IB";

// One example per row, written out by hand as the statement of what the row means: the row, the
// state before, the time in seconds, the event, the actions, and the state after
#[expect(
    clippy::too_many_lines,
    reason = "one example per row, read next to the table"
)]
fn row_examples(
    start: tokio::time::Instant,
) -> Vec<(
    &'static str,
    &'static str,
    u64,
    Event,
    Vec<Action>,
    &'static str,
)> {
    use OrderStatusKind as S;

    let rejected_by_system = Listing::Listed {
        status: S::Cancelled,
        perm_id: 9_055,
        filled: 0.0,
        completed_status: "Rejected by System: margin".to_string(),
        meaning: OrderMeaning::Rejected { created: true },
    };
    vec![
        (
            "LinkChanged",
            "Up 55:U:named/read@0",
            2,
            Event::Link(link_lost(start, 2, 0, 0)),
            vec![link_changed("up 0.0", "lost 0 0.0")],
            "Lost(2) 55:U:named/restore",
        ),
        (
            "LinkChangedUnmodeled",
            "Up 55:U:named/read@0",
            2,
            Event::Link(link_unmodeled(0, 1)),
            vec![gap("LinkChangedUnmodeled")],
            "Unmodeled#0.1 55:U:named/read@32",
        ),
        (
            "LinkUnchanged",
            "Lost(0) 55:U:named/restore",
            20,
            Event::Link(link_lost(start, 0, 0, 0)),
            vec![],
            "Lost(0) 55:U:named/restore",
        ),
        (
            "LinkTickLostTooLong",
            "Lost(0) 55:U:named/restore",
            600,
            Event::Tick,
            vec![warn(
                "TWS has reported its link to IB lost for over 600 s; IB's order lists are read for these orders once it reports it restored: O-55 (IB order ID 55)",
            )],
            "Lost(0,warned) 55:U:named/restore",
        ),
        (
            "LinkTickLostTooLongNoneWaiting",
            "Lost(0)",
            600,
            Event::Tick,
            vec![],
            "Lost(0)",
        ),
        ("LinkTickUnchanged", "Up", 1, Event::Tick, vec![], "Up"),
        (
            "OrderLinkChangeRestart",
            "Up 55:L1/sent@5/0",
            10,
            Event::Link(link_up(0, 1)),
            vec![link_changed("up 0.0", "up 0.1")],
            "Up#0.1 55:L1/read@10",
        ),
        (
            "OrderLinkChangeHeld",
            "Up 55:L1/sent@5/0",
            10,
            Event::Link(link_lost(start, 10, 0, 0)),
            vec![link_changed("up 0.0", "lost 0 0.0")],
            "Lost(10) 55:L1/restore",
        ),
        (
            "OrderTickGiveUp",
            "Up 55:U:named/read@600/0",
            605,
            Event::Tick,
            vec![error(GAVE_UP)],
            "Up 55:U:named/gaveup",
        ),
        (
            "OrderTickGiveUpApiPending",
            "Up 55:U:named/api@560/0",
            620,
            Event::Tick,
            vec![error(
                "Gave up checking IB order O-55 (IB order ID 55): TWS still lists it ApiPending, not yet created, and its next read would fall more than 600 s after its check began; it is left as it is until the link changes, a 1104 names it, or TWS answers a strategy cancel of it with 10147",
            )],
            "Up 55:U:named/gaveup",
        ),
        (
            "OrderTickReadDue",
            "Up 55:U:named/read@0",
            5,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/read@0* inflight",
        ),
        (
            "OrderTickNotDue",
            "Up 55:U:named/read@0",
            4,
            Event::Tick,
            vec![],
            "Up 55:U:named/read@0",
        ),
        (
            "OrderTickWaitsForRead",
            "Up 55:U:named/read@0 57:U:named/read@0* inflight",
            5,
            Event::Tick,
            vec![],
            "Up 55:U:named/read@0 57:U:named/read@0* inflight",
        ),
        (
            "OrderTickWaitsForDelay",
            "Up 55:U:named/read@0 delay@6 retry2",
            5,
            Event::Tick,
            vec![],
            "Up 55:U:named/read@0 delay@6 retry2",
        ),
        (
            "OrderCancelDue",
            "Up 55:L1/sent@5/0",
            5,
            Event::CancelDue {
                order_id: 55,
                facts: cleanup_pending(),
            },
            vec![Action::Request(Request::CancelNow(55))],
            "Up 55:L1/sent@5/0",
        ),
        (
            "OrderCancelDueDeferred",
            "Up 55:L1/sent@5/0",
            5,
            Event::CancelDue {
                order_id: 55,
                facts: facts_with(4 | 8),
            },
            vec![Action::Effect(Effect::ClearCleanupMark(55))],
            "Up 55:L0/read@5/0",
        ),
        (
            "OrderCancelDueDeferredRestarted",
            "Lost(6) 55:L1/restore",
            7,
            Event::CancelDue {
                order_id: 55,
                facts: facts_with(4 | 8),
            },
            vec![Action::Effect(Effect::ClearCleanupMark(55))],
            "Lost(6) 55:L0/restore",
        ),
        (
            "OrderCancelDueHeld",
            "Lost(6) 55:L1/restore",
            7,
            Event::CancelDue {
                order_id: 55,
                facts: cleanup_pending(),
            },
            vec![Action::Effect(Effect::ClearCleanupMark(55))],
            "Lost(6) 55:L0/restore",
        ),
        (
            "OrderCancelDueUntracked",
            "Up",
            5,
            Event::CancelDue {
                order_id: 55,
                facts: cleanup_pending(),
            },
            vec![Action::Effect(Effect::ClearCleanupMark(55))],
            "Up",
        ),
        (
            "OrderCancelDueUnconfirmed",
            "Up 55:U:named/read@0",
            5,
            Event::CancelDue {
                order_id: 55,
                facts: facts_with(4 | 8),
            },
            vec![
                Action::Effect(Effect::ClearCleanupMark(55)),
                gap("OrderCancelDueUnconfirmed"),
            ],
            "Up 55:U:named/read@0",
        ),
        (
            "ReadsSessionStarted",
            "Up 55:U:named/read@0* inflight",
            2,
            Event::Connected,
            vec![],
            "Up 55:U:named/read@2",
        ),
        (
            "ReadsTickInFlight",
            "Up inflight",
            5,
            Event::Tick,
            vec![],
            "Up inflight",
        ),
        (
            "ReadsTickDelayed",
            "Up delay@6 retry2",
            5,
            Event::Tick,
            vec![],
            "Up delay@6 retry2",
        ),
        (
            "ReadsTickStart",
            "Up 55:U:named/absent1@0 57:L0/read@26",
            30,
            Event::Tick,
            vec![reads(&[55])],
            "Up 55:U:named/absent1@0* 57:L0/read@26 inflight",
        ),
        ("ReadsTickNoneDue", "Up", 3, Event::Tick, vec![], "Up"),
        (
            "ReadsResultStale",
            "Up 55:U:named/read@0",
            5,
            read(&[(55, Listing::Absent)]),
            vec![],
            "Up 55:U:named/read@0",
        ),
        (
            "ReadsResultAmbiguous",
            "Up 55:U:named/read@0* inflight",
            5,
            read(&[(55, Listing::Ambiguous)]),
            vec![],
            "Up 55:U:named/read@0 delay@6 retry2",
        ),
        (
            "ReadsResultDone",
            "Up 55:U:named/read@0* inflight retry4",
            5,
            read(&[(55, Listing::Absent)]),
            vec![],
            "Up 55:U:named/absent1@0",
        ),
        (
            "ReadsFailureStale",
            "Up 55:U:named/read@0",
            5,
            read_failed(),
            vec![],
            "Up 55:U:named/read@0",
        ),
        (
            "ReadsFailureFirst",
            "Up 55:U:named/read@0* inflight retry2",
            5,
            read_failed(),
            vec![reads_failing("O-55 (IB order ID 55)")],
            "Up 55:U:named/read@0 delay@7 retry4 failing",
        ),
        (
            "ReadsFailureAgain",
            "Up 55:U:named/read@0* inflight retry2 failing",
            5,
            read_failed(),
            vec![],
            "Up 55:U:named/read@0 delay@7 retry4 failing",
        ),
        (
            "OrderNamedNew",
            "Up",
            0,
            named(&[55]),
            vec![],
            "Up 55:U:named/read@0",
        ),
        (
            "OrderNamedAgain",
            "Up 55:U:10147/absent1@0",
            10,
            named(&[55]),
            vec![],
            "Up 55:U:named/read@10/0",
        ),
        (
            "OrderNamedLinked",
            "Up 55:L1/sent@5/0",
            8,
            named(&[55]),
            vec![],
            "Up 55:L1/read@8/0",
        ),
        (
            "OrderMissedDeferred",
            "Up",
            0,
            timed_out_with(55, strategy_pending()),
            vec![],
            "Up",
        ),
        (
            "OrderMissedNew",
            "Lost(0)",
            1,
            timed_out(&[55]),
            vec![timed_out_error(55)],
            "Lost(0) 55:L0/restore",
        ),
        (
            "OrderMissedAgain",
            "Up 55:L2nf/absent1@0",
            10,
            timed_out(&[55]),
            vec![timed_out_error(55)],
            "Up 55:L2nf/read@10",
        ),
        (
            "OrderReportedUntracked",
            "Up",
            0,
            seen(55, S::Submitted),
            vec![],
            "Up",
        ),
        (
            "OrderReportedApiPending",
            "Up 55:U:named/read@0",
            1,
            seen(55, S::ApiPending),
            vec![],
            "Up 55:U:named/read@0",
        ),
        (
            "OrderReportedUnmodeled",
            "Up 55:U:named/read@0",
            1,
            seen(55, S::Unknown("Parked".to_string())),
            vec![gap("OrderReportedUnmodeled")],
            "Up 55:U:named/read@0",
        ),
        (
            "OrderReportedCancelStatus",
            "Up 55:U:named/read@0",
            1,
            seen(55, S::Cancelled),
            vec![gap("OrderReportedCancelStatus")],
            "Up 55:U:named/read@0",
        ),
        (
            "OrderReportedUnconfirmed",
            "Up 55:U:named/read@0",
            1,
            seen(55, S::Submitted),
            vec![],
            "Up",
        ),
        (
            "OrderReportedLinkedCanceled",
            "Up 55:L1/sent@5/0",
            5,
            Event::OrderReported {
                order_id: 55,
                report: Report::OpenOrder(S::Cancelled),
            },
            vec![],
            "Up 55:L1/sent@5/0",
        ),
        (
            "OrderReportedLinkedTransmitted",
            "Up 55:L0/read@0",
            1,
            seen(55, S::Submitted),
            vec![],
            "Up 55:L0t/read@0",
        ),
        (
            "OrderClosedUntracked",
            "Up",
            0,
            Event::OrderClosed(55),
            vec![],
            "Up",
        ),
        (
            "OrderClosed",
            "Up 55:L0/read@0",
            1,
            Event::OrderClosed(55),
            vec![],
            "Up",
        ),
        (
            "OrderConfirmedLinkedHeld",
            "Up 55:L1/sent@5/0",
            5,
            confirmed(55, false, true),
            vec![reject(55, LINKED_HELD_DISCARDED_REJECTION)],
            "Up",
        ),
        (
            "OrderConfirmedLinkedSeen",
            "Up 55:L1/sent@5/0",
            5,
            confirmed(55, true, true),
            vec![accepted_then_canceled(55)],
            "Up",
        ),
        (
            "OrderConfirmedLinkedTransmitted",
            "Up 55:L1t/sent@5/0",
            5,
            confirmed(55, false, true),
            vec![accepted_then_canceled(55)],
            "Up",
        ),
        (
            "OrderConfirmedHeld",
            "Up",
            0,
            confirmed(55, false, true),
            vec![reject(55, LINKED_HELD_DISCARDED_REJECTION)],
            "Up",
        ),
        (
            "OrderConfirmedCleanupSeen",
            "Up",
            0,
            confirmed(55, true, true),
            vec![accepted_then_canceled(55)],
            "Up",
        ),
        (
            "OrderConfirmedCanceled",
            "Up 55:U:named/read@0",
            1,
            confirmed(55, false, false),
            vec![accepted_then_canceled(55)],
            "Up",
        ),
        (
            "OrderRefusedStrategyNotFoundNew",
            "Up",
            0,
            not_found(55, false),
            vec![cancel_rejected(55)],
            "Up 55:U:10147/read@0",
        ),
        (
            "OrderRefusedStrategyNotFoundRestarted",
            "Up 55:U:named/gaveup",
            700,
            not_found(55, false),
            vec![cancel_rejected(55)],
            "Up 55:U:named/read@700",
        ),
        (
            "OrderRefusedStrategyNotFoundKept",
            "Up 55:U:named/absent1@0",
            10,
            not_found(55, false),
            vec![cancel_rejected(55)],
            "Up 55:U:named/absent1@0",
        ),
        (
            "OrderRefusedStrategyNotFoundLinked",
            "Up 55:L0/read@0",
            2,
            not_found(55, false),
            vec![cancel_rejected(55)],
            "Up 55:L0nf/read@2/0",
        ),
        (
            "OrderRefusedStrategyNotFoundAccepted",
            "Up",
            0,
            refused(55, 10147, facts_with(1 | 4)),
            vec![
                refused_rejected(55, 10147),
                Action::Effect(Effect::RunPresenceCheck(55)),
            ],
            "Up",
        ),
        (
            "OrderRefusedStrategyOther",
            "Up",
            0,
            refused(55, 10148, strategy_pending()),
            vec![
                refused_rejected(55, 10148),
                Action::Effect(Effect::RunPresenceCheck(55)),
            ],
            "Up",
        ),
        (
            "OrderRefusedCleanupNotFoundNew",
            "Up",
            0,
            not_found(55, true),
            vec![Action::Effect(Effect::ClearCleanupMark(55))],
            "Up 55:L1nf/read@0",
        ),
        (
            "OrderRefusedCleanupNotFoundLinked",
            "Up 55:L0t/read@0",
            3,
            not_found(55, true),
            vec![Action::Effect(Effect::ClearCleanupMark(55))],
            "Up 55:L1nft/read@3/0",
        ),
        (
            "OrderRefusedCleanupNotFoundAccepted",
            "Up",
            0,
            refused(55, 10147, facts_with(1 | 8)),
            vec![Action::Effect(Effect::ClearCleanupMark(55))],
            "Up",
        ),
        (
            "OrderRefusedCleanupOther",
            "Up 55:L1/sent@5/0",
            5,
            refused(55, 161, cleanup_pending()),
            vec![Action::Effect(Effect::ClearCleanupMark(55))],
            "Up 55:L1/sent@5/0",
        ),
        (
            "OrderRefusedCleanupUnexpected",
            "Up",
            0,
            refused(55, 200, cleanup_pending()),
            vec![gap("OrderRefusedCleanupUnexpected")],
            "Up",
        ),
        (
            "OrderRefusedUnmodeled",
            "Up 55:U:named/read@0",
            1,
            refused_unmodeled(55, strategy_pending()),
            vec![gap("OrderRefusedUnmodeled")],
            "Up 55:U:named/read@0",
        ),
        (
            "OrderRefusedUnpending",
            "Up",
            0,
            refused(55, 10148, OrderFacts::default()),
            vec![gap("OrderRefusedUnpending")],
            "Up",
        ),
        (
            "OrderUnsentUntracked",
            "Up",
            0,
            Event::CancelFailed(55),
            vec![Action::Effect(Effect::ClearCleanupMark(55))],
            "Up",
        ),
        (
            "OrderUnsentUnconfirmed",
            "Up 55:U:named/read@0",
            1,
            Event::CancelFailed(55),
            vec![
                Action::Effect(Effect::ClearCleanupMark(55)),
                gap("OrderUnsentUnconfirmed"),
            ],
            "Up 55:U:named/read@0",
        ),
        (
            "OrderUnsentResent",
            "Up 55:L1/sent@5/0",
            5,
            Event::CancelFailed(55),
            vec![Action::Effect(Effect::ClearCleanupMark(55))],
            "Up 55:L0/read@5/0",
        ),
        (
            "OrderUnsentUncounted",
            "Lost(6) 55:L1/restore",
            7,
            Event::CancelFailed(55),
            vec![Action::Effect(Effect::ClearCleanupMark(55))],
            "Lost(6) 55:L0/restore",
        ),
        (
            "OrderListingUnjudged",
            "Up 55:U:named/read@0 57:U:named/read@0* inflight",
            5,
            read(&[(55, Listing::Absent), (57, Listing::Absent)]),
            vec![],
            "Up 55:U:named/read@0 57:U:named/absent1@0",
        ),
        (
            "OrderListedSettledByReports",
            "Up 55:U:named/read@0* inflight",
            5,
            read_facts(55, finished(S::Cancelled), facts_with(1)),
            vec![],
            "Up",
        ),
        (
            "OrderListedAmbiguous",
            "Up 55:U:named/read@0* inflight",
            5,
            read(&[(55, Listing::Ambiguous)]),
            vec![],
            "Up 55:U:named/read@0 delay@6 retry2",
        ),
        (
            "OrderListedUnsettled",
            "Up 55:U:named/absent1@0* inflight",
            35,
            read(&[(
                55,
                listed_as(S::Submitted, 0.0, "", OrderMeaning::Unsettled),
            )]),
            vec![],
            "Up 55:U:named/read@35/0 delay@36 retry2",
        ),
        (
            "OrderListedUnmodeled",
            "Up 55:U:named/read@0* inflight",
            5,
            read(&[(55, listed(S::Unknown("Parked".to_string()), 0.0))]),
            vec![gap("OrderListedUnmodeled")],
            "Up 55:U:named/read@0 delay@6 retry2",
        ),
        (
            "OrderListedApiPending",
            "Up 55:U:named/absent1@0* inflight",
            30,
            read(&[(55, listed(S::ApiPending, 0.0))]),
            vec![],
            "Up 55:U:named/api@30/0",
        ),
        (
            "OrderListedRejected",
            "Up 55:L1/sent@5/0* inflight",
            10,
            read(&[(55, rejected_by_system)]),
            vec![reject(55, "Rejected by System: margin")],
            "Up",
        ),
        (
            "OrderListedCanceled",
            "Up 55:U:10147/read@0* inflight",
            5,
            read(&[(55, finished(S::Cancelled))]),
            vec![Action::Effect(Effect::EmitCanceled {
                order_id: 55,
                perm_id: 9_055,
            })],
            "Up",
        ),
        (
            "OrderListedFilledUnconfirmed",
            "Up 55:U:named/read@0* inflight",
            5,
            read(&[(55, finished(S::Filled))]),
            vec![
                warn(
                    "Order O-55 (IB order ID 55) filled at IB after TWS named it pending creation or answered its cancel with 10147; its fills arrive through the update stream",
                ),
                Action::Effect(Effect::ClearCleanupMark(55)),
            ],
            "Up",
        ),
        (
            "OrderListedFilledLinked",
            "Up 55:L2t/sent@10/0* inflight",
            15,
            read(&[(55, finished(S::Filled))]),
            vec![
                warn(
                    "Order O-55 (IB order ID 55) filled at IB although its linked orders were rejected unsent; its fills arrive through the update stream",
                ),
                Action::Effect(Effect::ClearCleanupMark(55)),
            ],
            "Up",
        ),
        (
            "OrderListedWorkingUnconfirmed",
            "Up 55:U:named/read@0* inflight",
            5,
            read(&[(55, working(0.0))]),
            vec![],
            "Up",
        ),
        (
            "OrderListedAbsentOnce",
            "Up 55:U:named/read@0* inflight",
            5,
            read(&[(55, Listing::Absent)]),
            vec![],
            "Up 55:U:named/absent1@0",
        ),
        (
            "OrderListedAbsentTwice",
            "Up 55:U:10147/absent1@0* inflight",
            30,
            read(&[(55, Listing::Absent)]),
            vec![reject(55, CANCEL_NOT_FOUND_REJECTION)],
            "Up",
        ),
        (
            "OrderListedLinkedAbsentOnce",
            "Up 55:L1nf/sent@5/0* inflight",
            10,
            read(&[(55, Listing::Absent)]),
            vec![],
            "Up 55:L1nf/absent1@5/0",
        ),
        (
            "OrderListedLinkedAbsentTransmitted",
            "Up 55:L1nft/absent1@0* inflight",
            30,
            read(&[(55, Listing::Absent)]),
            vec![
                error(
                    "Order O-55 (IB order ID 55) of a linked list sent in part was reported by IB, yet TWS answered its cancel with 10147 and IB lists it nowhere; its venue state needs reconciliation",
                ),
                Action::Effect(Effect::ClearCleanupMark(55)),
            ],
            "Up",
        ),
        (
            "OrderListedLinkedAbsentTwice",
            "Up 55:L1nf/absent1@0* inflight",
            30,
            read(&[(55, Listing::Absent)]),
            vec![reject(55, LINKED_NOT_FOUND_REJECTION)],
            "Up",
        ),
        (
            "OrderListedLinkedAbsentDeferred",
            "Up 55:L1/sent@5/0* inflight",
            10,
            read_with(&[(55, Listing::Absent)], true),
            vec![],
            "Up 55:L1/read@10/0",
        ),
        (
            "OrderListedLinkedAbsentExhausted",
            "Up 55:L3/sent@15/0* inflight",
            20,
            read(&[(55, Listing::Absent)]),
            vec![error(EXHAUSTED_ABSENT)],
            "Up",
        ),
        (
            "OrderListedLinkedAbsentExhaustedTransmitted",
            "Up 55:L3t/sent@15/0* inflight",
            20,
            read(&[(55, Listing::Absent)]),
            vec![
                error(EXHAUSTED_ABSENT),
                Action::Effect(Effect::ClearCleanupMark(55)),
            ],
            "Up",
        ),
        (
            "OrderListedLinkedAbsentCancel",
            "Up 55:L0/read@0* inflight",
            5,
            read(&[(55, Listing::Absent)]),
            cancelling(55, ABSENT_HELD),
            "Up 55:L1/sent@5/0",
        ),
        (
            "OrderListedLinkedInconclusiveDeferred",
            "Up 55:L1/sent@5/0* inflight",
            10,
            read_with(&[(55, listed(S::ApiPending, 0.0))], true),
            vec![],
            "Up 55:L1/read@10/0",
        ),
        (
            "OrderListedLinkedInconclusiveExhausted",
            "Up 55:L3/sent@15/0* inflight",
            20,
            read(&[(55, Listing::Ambiguous)]),
            vec![error(
                "Order O-55 (IB order ID 55) of a linked list sent in part stays unresolved after 3 cancels: IB lists it only ambiguously; resolve it at IB",
            )],
            "Up",
        ),
        (
            "OrderListedLinkedInconclusiveExhaustedTransmitted",
            "Up 55:L3t/sent@15/0* inflight",
            20,
            read(&[(55, listed(S::ApiPending, 0.0))]),
            vec![
                error(
                    "Order O-55 (IB order ID 55) of a linked list sent in part stays unresolved after 3 cancels: IB lists it ApiPending, not yet created; resolve it at IB",
                ),
                Action::Effect(Effect::ClearCleanupMark(55)),
            ],
            "Up",
        ),
        (
            "OrderListedLinkedInconclusiveCancel",
            "Up 55:L1/sent@5/0* inflight",
            10,
            read(&[(55, Listing::Ambiguous)]),
            cancelling(55, "lists it only ambiguously"),
            "Up 55:L2/sent@10/0",
        ),
        (
            "OrderListedLinkedWorkingDeferred",
            "Up 55:L3/sent@15/0* inflight",
            20,
            read_with(&[(55, working(0.0))], true),
            vec![],
            "Up 55:L3t/read@20/0",
        ),
        (
            "OrderListedLinkedWorkingExhausted",
            "Up 55:L3t/sent@15/0* inflight",
            20,
            read(&[(55, working(0.0))]),
            vec![
                error(EXHAUSTED_WORKING),
                Action::Effect(Effect::ClearCleanupMark(55)),
            ],
            "Up",
        ),
        (
            "OrderListedLinkedWorkingCancel",
            "Up 55:L1nf/read@6/0* inflight",
            11,
            read(&[(55, working(0.0))]),
            cancelling(55, "lists it working"),
            "Up 55:L2nft/sent@11/0",
        ),
    ]
}

// Each row's hand-written example applies that row, returns exactly the actions written, and
// leaves exactly the state written; every row has one example
#[rstest]
fn test_every_row_has_an_example_that_holds() {
    let start = tokio::time::Instant::now();
    let examples = row_examples(start);
    let mut names: Vec<_> = examples.iter().map(|(name, ..)| *name).collect();
    names.sort_unstable();
    let mut rows: Vec<_> = TRANSITIONS.iter().map(|row| row.name).collect();
    rows.sort_unstable();
    assert_eq!(names, rows, "one example per row");

    for (name, before, secs, event, actions, after) in examples {
        let mut machine = parse_state(before, start);
        let now = start + Duration::from_secs(secs);
        let label = format!("example of {name}: {before} at {secs} s, {event:?}");
        let (_, visits) = walk(&machine, &event, now, &|| label.clone());
        assert!(
            visits.iter().any(|visit| visit.row.name == name),
            "{label} applied {:?}",
            visits
                .iter()
                .map(|visit| visit.row.name)
                .collect::<Vec<_>>()
        );
        let returned = machine.step(event, now);
        assert!(
            returned.len() == actions.len()
                && returned
                    .iter()
                    .zip(&actions)
                    .all(|(actual, expected)| same_action(actual, expected)),
            "{label} returned {returned:?}, expected {actions:?}"
        );
        assert_eq!(describe(&machine, start), after, "state after the {label}");
    }
}
