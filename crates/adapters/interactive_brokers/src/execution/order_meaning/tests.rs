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

//! The rows of [`order_meaning`], for notices and for statuses. Each row names what it covers,
//! the meaning it gives, and its evidence. A row covers the product of its columns: every
//! combination of the values it lists, and a recording shows each value it lists in the
//! combinations the row's evidence names. A combination no row covers falls to a fallback row
//! that gives [`Unsettled`](OrderMeaning::Unsettled). The tests run every listed code and status
//! value, and a sample of unlisted codes, against every last status and pending request, and fail
//! when a combination meets no row or more than one, or when `order_meaning` differs from the
//! row. The text column holds the code's own predicate; the inputs include texts that separate
//! each predicate from its near misses.

use ibapi::orders::{Order, OrderState};
use rstest::rstest;

use super::{
    super::{spec_evidence, spec_gap::take_gaps},
    *,
};

const MEANINGS: &str = include_str!("MEANINGS.md");

fn test_notice(code: i32, message: impl Into<String>) -> Notice {
    Notice {
        request_id: None,
        code,
        message: message.into(),
        error_time: None,
        advanced_order_reject_json: None,
    }
}

const NAMES_1104: &str = "orders.md#orders-tws-names-in-1104";
const BAND: &str = "orders.md#order-rejections-outside-the-200-399-band";
const DISCARDS: &str = "orders.md#orders-tws-discards-461-and-10311";
const NEVER_ACKNOWLEDGED: &str =
    "orders.md#orders-tws-never-acknowledges-apipending-and-apicancelled-with-perm-id-0";
const REFUSED_MODIFIES: &str = "orders.md#refused-modifies-leave-the-order-working";
const REFUSED_NEW_CONNECTION: &str = "orders.md#refused-modifies-from-a-new-connection";
const REJECTED_201: &str = "orders.md#order-rejected-with-201-events-and-listings";
const DELTA_NEUTRAL: &str = "orders.md#adjusted_order_type-and-delta_neutral_order_type-echo";
const CANCEL_REFUSALS: &str = "orders.md#cancel-refusals";
const CANCEL_IN_FLIGHT: &str = "orders.md#161-after-a-discard-and-a-cancel-while-one-is-in-flight";
const CANCEL_REPLIES: &str = "orders.md#202-follows-its-own-connections-cancelled";
const NEW_CONNECTION: &str =
    "orders.md#cancel-from-a-new-connection-of-an-order-finished-on-an-earlier-one";
const HELD: &str = "orders.md#held-orders-listings-cancel-sequence-other-clients-release";
const NON_US: &str = "orders.md#non-us-orders-outside-and-during-the-trading-session";
const EXERCISE_REPLIES: &str = "orders.md#exercise_options-replies";
const CASH_QUANTITY: &str = "orders.md#cash-quantity";
const OPTION_ACK: &str = "orders.md#option-orders-acknowledged-late";
const WHY_HELD: &str = "orders.md#why_held-values";
const SHORT_SALES: &str = "orders.md#short-sales-locate-hold-and-not-available-for-short-sale";
const MODIFY_ROUTING: &str = "orders.md#modify-and-directed-routing-refusals";
const COMMISSION: &str = "orders.md#commission-report-timing-and-values";
const OCA: &str = "orders.md#oca-groups";
const BRACKET_CHILD: &str = "orders.md#bracket-child-quantity-follows-the-parent";
const WEEKEND_CANCEL: &str =
    "orders.md#weekend-cancel-of-a-presubmitted-es-order-wedges-in-pendingcancel";
const OPEN_EXCLUDES: &str = "orders.md#open_orders-excludes-finished-orders";
const COMPLETED_TOTAL: &str = "orders.md#completed-order-totalquantity-is-the-unfilled-quantity";
const COMPLETED_IDS: &str = "orders.md#completed-order-ids-can-be-0";
const CRYPTO: &str = "orders.md#crypto-orders-on-paxos-time-in-force-and-cash-quantity";
const ACCEPTED_MODIFY: &str = "orders.md#frames-after-an-accepted-modify";
const FILL_OVERTAKES_CANCEL: &str = "orders.md#a-fill-overtakes-a-cancel";
const OUTSIDE_RTH: &str = "orders.md#outside_rth-draws-2109-where-tws-ignores-it";

const ASSUMED_201_UNSETTLED: &str =
    "ASSUMED: A 201 for a working order with no request of the caller pending";
const ASSUMED_201_FIRST: &str = "ASSUMED: A 201 that arrives before any status for the order";
const ASSUMED_GATEWAY_NEW_CONNECTION: &str =
    "ASSUMED: Cancel from a new connection an order finished on an earlier one, on IB Gateway";
const ASSUMED_LOCATE: &str = "ASSUMED: An Inactive short sale held for a locate";
const ASSUMED_135: &str = "ASSUMED: A 135 for an order id TWS does not know";
const ASSUMED_RESTORE: &str =
    "ASSUMED: A status after ApiPending for an order created at the restore of an outage";
const ASSUMED_MODIFY_ACCEPTED: &str =
    "ASSUMED: Statuses and listed rows of an order with an accepted modify";
const ASSUMED_INACTIVE_MODIFY: &str =
    "ASSUMED: An Inactive status after a refused modify of a working order";
const ASSUMED_INACTIVE_104: &str = "ASSUMED: A 104 for a modify of an Inactive order";

const ASSUMED_OWN_ID_10318: &str =
    "ASSUMED: A 10318 under the order's own id with a modify pending";
const ASSUMED_NEW_ORDER_REFUSAL: &str = "ASSUMED: A 388, 10243 or 10318 refusal of a new order";
const ASSUMED_388_MODIFY: &str = "ASSUMED: A 388 on a modify of a working order";

const LIBRARY_NOT_RECORDED: &str =
    "LIBRARY: no recording shows this combination, so it settles nothing; read the order lists";

/// The last status TWS sent, in the classes the rows tell apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Last {
    None,
    ApiPending,
    Working,
    PendingCancel,
    Filled,
    Cancelled,
    Inactive,
    Other,
}

/// The caller's pending request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pend {
    None,
    Place,
    Modify,
    Cancel,
}

const ANY_LAST: &[Last] = &[
    Last::None,
    Last::ApiPending,
    Last::Working,
    Last::PendingCancel,
    Last::Filled,
    Last::Cancelled,
    Last::Inactive,
    Last::Other,
];
const NO_STATUS: &[Last] = &[Last::None];
const UNACKNOWLEDGED: &[Last] = &[Last::None, Last::ApiPending];
const WORKING: &[Last] = &[Last::Working];
const API_PENDING: &[Last] = &[Last::ApiPending];
const PENDING_CANCEL: &[Last] = &[Last::PendingCancel];

const ANY_PEND: &[Pend] = &[Pend::None, Pend::Place, Pend::Modify, Pend::Cancel];
const NO_REQUEST: &[Pend] = &[Pend::None];
const PLACE: &[Pend] = &[Pend::Place];
const MODIFY: &[Pend] = &[Pend::Modify];
const CANCEL: &[Pend] = &[Pend::Cancel];
const NONE_OR_PLACE: &[Pend] = &[Pend::None, Pend::Place];
const NONE_OR_CANCEL: &[Pend] = &[Pend::None, Pend::Cancel];
const NONE_OR_MODIFY: &[Pend] = &[Pend::None, Pend::Modify];

const KNOWN_STATES: [&str; 9] = [
    "ApiPending",
    "PendingSubmit",
    "PendingCancel",
    "PreSubmitted",
    "Submitted",
    "ApiCancelled",
    "Cancelled",
    "Filled",
    "Inactive",
];

fn warning_line(text: &str) -> bool {
    text.lines()
        .any(|line| line.trim_start().starts_with("Warning:"))
}

fn reason(text: &str) -> Option<&str> {
    text.split_once("reason:").map(|(_, reason)| reason.trim())
}

fn reason_empty(text: &str) -> bool {
    reason(text) == Some("")
}

fn reason_discarded(text: &str) -> bool {
    reason(text).is_some_and(|reason| reason.to_lowercase().contains("discarded"))
}

fn state_with_space(text: &str) -> Option<&str> {
    text.split_once("state: ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .map(|word| word.trim_end_matches(['.', ',']))
}

fn state_pending_cancel(text: &str) -> bool {
    state_with_space(text) == Some("PendingCancel")
}

fn state_filled(text: &str) -> bool {
    state_with_space(text) == Some("Filled")
}

fn state_cancelled(text: &str) -> bool {
    state_with_space(text) == Some("Cancelled")
}

fn state_word(text: &str) -> Option<&str> {
    text.split_once("state:")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .map(|word| word.trim_end_matches(['.', ',']))
        .filter(|word| !word.is_empty())
}

fn state_unknown_or_missing(text: &str) -> bool {
    state_word(text).is_none_or(|word| !KNOWN_STATES.contains(&word))
}

enum Text {
    Any,
    When(&'static str, fn(&str) -> bool),
}

enum Which {
    /// These codes.
    Codes(&'static [i32]),
    /// Any code a row of `Codes` lists, in a context no such row covers.
    Listed,
    /// A code no row lists, of one of these categories.
    Category(&'static [NoticeCategory]),
}

enum Out {
    Is(Option<OrderMeaning>),
    /// `CancelRefused(InState)` with the state the text names, or none.
    InState,
}

struct Row {
    name: &'static str,
    which: Which,
    text: Text,
    last: &'static [Last],
    pending: &'static [Pend],
    out: Out,
    gap: bool,
    evidence: &'static [&'static str],
}

fn row(
    name: &'static str,
    which: Which,
    text: Text,
    last: &'static [Last],
    pending: &'static [Pend],
    out: Out,
    evidence: &'static [&'static str],
) -> Row {
    Row {
        name,
        which,
        text,
        last,
        pending,
        out,
        gap: false,
        evidence,
    }
}

fn is(meaning: OrderMeaning) -> Out {
    Out::Is(Some(meaning))
}

fn rejected(created: bool) -> OrderMeaning {
    OrderMeaning::Rejected { created }
}

fn modify_refused(finished: bool) -> OrderMeaning {
    OrderMeaning::ModifyRefused { finished }
}

fn cancelled(discarded: bool) -> OrderMeaning {
    OrderMeaning::Cancelled { discarded }
}

fn refused(reply: CancelReply) -> OrderMeaning {
    OrderMeaning::CancelRefused(reply)
}

fn in_state(state: Option<OrderStatusKind>) -> OrderMeaning {
    refused(CancelReply::InState { state })
}

fn working(hold: Option<Hold>) -> OrderMeaning {
    OrderMeaning::Working { hold }
}

fn rows() -> Vec<Row> {
    use Which::{Category, Codes, Listed};
    let mut rows = vec![
        row(
            "1104 before any status",
            Codes(&[1104]),
            Text::Any,
            NO_STATUS,
            NONE_OR_PLACE,
            is(OrderMeaning::AwaitingCreation),
            &[NAMES_1104],
        ),
        row(
            "1104 after ApiPending",
            Codes(&[1104]),
            Text::Any,
            API_PENDING,
            NO_REQUEST,
            is(OrderMeaning::AwaitingCreation),
            &[NAMES_1104],
        ),
        row(
            "200 before creation",
            Codes(&[200]),
            Text::Any,
            NO_STATUS,
            NONE_OR_PLACE,
            is(rejected(false)),
            &[MODIFY_ROUTING, NAMES_1104],
        ),
        row(
            "refused at entry",
            Codes(&[110, 10244, 10317]),
            Text::Any,
            NO_STATUS,
            PLACE,
            is(rejected(false)),
            &[BAND],
        ),
        row(
            "refused at entry, lot size and fractional quantity",
            Codes(&[388, 10243, 10318]),
            Text::Any,
            NO_STATUS,
            PLACE,
            is(rejected(false)),
            &[DISCARDS, REFUSED_MODIFIES, ASSUMED_NEW_ORDER_REFUSAL],
        ),
        row(
            "388 on a change to a working order",
            Codes(&[388]),
            Text::Any,
            WORKING,
            MODIFY,
            is(modify_refused(false)),
            &[ASSUMED_388_MODIFY],
        ),
        row(
            "duplicate id on a new order",
            Codes(&[103]),
            Text::Any,
            NO_STATUS,
            PLACE,
            is(rejected(false)),
            &[BAND],
        ),
        row(
            "duplicate id on a change",
            Codes(&[103]),
            Text::Any,
            NO_STATUS,
            MODIFY,
            is(modify_refused(false)),
            &[REFUSED_MODIFIES, REFUSED_NEW_CONNECTION],
        ),
        row(
            "discarded at entry",
            Codes(&[461, 10311]),
            Text::Any,
            NO_STATUS,
            PLACE,
            is(rejected(true)),
            &[DISCARDS],
        ),
        row(
            "201 after Inactive",
            Codes(&[201]),
            Text::Any,
            &[Last::Inactive],
            NO_REQUEST,
            is(rejected(true)),
            &[REJECTED_201, OCA],
        ),
        row(
            "201 or 321 on a change to a working order",
            Codes(&[201, 321]),
            Text::Any,
            WORKING,
            MODIFY,
            is(modify_refused(false)),
            &[REFUSED_MODIFIES],
        ),
        row(
            "201 after Filled",
            Codes(&[201]),
            Text::Any,
            &[Last::Filled],
            MODIFY,
            is(modify_refused(true)),
            &[REFUSED_MODIFIES],
        ),
        row(
            "201 on a working order with nothing pending",
            Codes(&[201]),
            Text::Any,
            WORKING,
            NO_REQUEST,
            is(OrderMeaning::Unsettled),
            &[ASSUMED_201_UNSETTLED],
        ),
        row(
            "201 before any status",
            Codes(&[201]),
            Text::Any,
            NO_STATUS,
            PLACE,
            is(rejected(true)),
            &[ASSUMED_201_FIRST],
        ),
        row(
            "321 on a new order (IB Gateway)",
            Codes(&[321]),
            Text::Any,
            NO_STATUS,
            PLACE,
            is(rejected(false)),
            &[DELTA_NEUTRAL],
        ),
        row(
            "104 on a change",
            Codes(&[104]),
            Text::Any,
            &[Last::Filled, Last::Cancelled],
            MODIFY,
            is(modify_refused(true)),
            &[REFUSED_MODIFIES],
        ),
        row(
            "104 on a change of an Inactive order",
            Codes(&[104]),
            Text::Any,
            &[Last::Inactive],
            MODIFY,
            is(modify_refused(true)),
            &[ASSUMED_INACTIVE_104],
        ),
        row(
            "change refused, order working",
            Codes(&[105, 329, 434, 10067, 10241]),
            Text::Any,
            WORKING,
            MODIFY,
            is(modify_refused(false)),
            &[REFUSED_MODIFIES],
        ),
        row(
            "change refused under request id 0",
            Codes(&[355, 10242]),
            Text::Any,
            WORKING,
            MODIFY,
            is(modify_refused(false)),
            &[REFUSED_MODIFIES],
        ),
        row(
            "change refused under request id 0, 10318",
            Codes(&[10318]),
            Text::Any,
            WORKING,
            MODIFY,
            is(modify_refused(false)),
            &[REFUSED_MODIFIES, ASSUMED_OWN_ID_10318],
        ),
        row(
            "202 with a discard",
            Codes(&[202]),
            Text::When(
                "the reason contains `discarded`, in any case",
                reason_discarded,
            ),
            &[Last::Cancelled],
            NO_REQUEST,
            is(cancelled(true)),
            &[HELD, DISCARDS],
        ),
        row(
            "202 with an empty reason",
            Codes(&[202]),
            Text::When("the reason is empty", reason_empty),
            &[Last::Cancelled],
            NO_REQUEST,
            is(cancelled(false)),
            &[CANCEL_REPLIES, CANCEL_IN_FLIGHT],
        ),
        row(
            "10147 for an order TWS never created",
            Codes(&[10147]),
            Text::Any,
            UNACKNOWLEDGED,
            CANCEL,
            is(refused(CancelReply::NotFound)),
            &[CANCEL_REFUSALS, NAMES_1104, HELD],
        ),
        row(
            "10147 after a status",
            Codes(&[10147]),
            Text::Any,
            &[
                Last::Working,
                Last::PendingCancel,
                Last::Filled,
                Last::Cancelled,
                Last::Inactive,
                Last::Other,
            ],
            CANCEL,
            is(refused(CancelReply::NotFound)),
            &[NON_US, NEW_CONNECTION, ASSUMED_GATEWAY_NEW_CONNECTION],
        ),
        row(
            "10148 for a cancel in flight",
            Codes(&[10148]),
            Text::When("the state is `PendingCancel`", state_pending_cancel),
            &[Last::Working, Last::PendingCancel],
            CANCEL,
            is(OrderMeaning::CancelInFlight),
            &[CANCEL_IN_FLIGHT],
        ),
        row(
            "10148 for a filled order",
            Codes(&[10148]),
            Text::When("the state is `Filled`", state_filled),
            &[Last::Filled],
            CANCEL,
            is(in_state(Some(OrderStatusKind::Filled))),
            &[CANCEL_REFUSALS],
        ),
        row(
            "10148 for a filled order, no status known",
            Codes(&[10148]),
            Text::When("the state is `Filled`", state_filled),
            &[Last::None],
            CANCEL,
            is(in_state(Some(OrderStatusKind::Filled))),
            &[NEW_CONNECTION, ASSUMED_GATEWAY_NEW_CONNECTION],
        ),
        row(
            "10148 for a cancelled order",
            Codes(&[10148]),
            Text::When("the state is `Cancelled`", state_cancelled),
            &[Last::None, Last::Cancelled],
            CANCEL,
            is(in_state(Some(OrderStatusKind::Cancelled))),
            &[HELD, NEW_CONNECTION],
        ),
        row(
            "10148 with an unknown or missing state",
            Codes(&[10148]),
            Text::When(
                "the text names no state, or one that is not an order status",
                state_unknown_or_missing,
            ),
            ANY_LAST,
            CANCEL,
            Out::InState,
            &[
                "LIBRARY: a state ibapi does not know is kept as Unknown, and a text with no state names none",
            ],
        ),
        row(
            "161 after Cancelled",
            Codes(&[161]),
            Text::Any,
            &[Last::Cancelled],
            NO_REQUEST,
            is(cancelled(true)),
            &[HELD, DISCARDS],
        ),
        row(
            "399 with a Warning line",
            Codes(&[399]),
            Text::When("a line starts with `Warning:`", warning_line),
            NO_STATUS,
            PLACE,
            is(OrderMeaning::Advisory),
            &[NON_US],
        ),
        row(
            "399 otherwise",
            Codes(&[399]),
            Text::When("no line starts with `Warning:`", |text| !warning_line(text)),
            ANY_LAST,
            ANY_PEND,
            is(OrderMeaning::Unsettled),
            &[CASH_QUANTITY],
        ),
        row(
            "10349 on an exercise_options request",
            Codes(&[10349]),
            Text::Any,
            NO_STATUS,
            PLACE,
            is(OrderMeaning::Advisory),
            &[EXERCISE_REPLIES],
        ),
        row(
            "2109",
            Codes(&[2109]),
            Text::Any,
            ANY_LAST,
            ANY_PEND,
            is(OrderMeaning::Advisory),
            &[OUTSIDE_RTH],
        ),
        row(
            "404",
            Codes(&[404]),
            Text::Any,
            ANY_LAST,
            ANY_PEND,
            is(working(Some(Hold::Locate))),
            &[SHORT_SALES],
        ),
        row(
            "135",
            Codes(&[135]),
            Text::Any,
            ANY_LAST,
            ANY_PEND,
            is(OrderMeaning::Unsettled),
            &[ASSUMED_135],
        ),
        row(
            "a listed code in another context",
            Listed,
            Text::Any,
            ANY_LAST,
            ANY_PEND,
            is(OrderMeaning::Unsettled),
            &[LIBRARY_NOT_RECORDED],
        ),
        row(
            "another code of the order or error categories",
            Category(&[
                NoticeCategory::OrderRejection,
                NoticeCategory::OrderChangeRejection,
                NoticeCategory::RequestError,
                NoticeCategory::Error,
            ]),
            Text::Any,
            ANY_LAST,
            ANY_PEND,
            is(OrderMeaning::Unsettled),
            &["LIBRARY: a code no row lists proves nothing about an order"],
        ),
        row(
            "another code of no order category",
            Category(&[
                NoticeCategory::Cancellation,
                NoticeCategory::Warning,
                NoticeCategory::SystemMessage,
                NoticeCategory::DataAdvisory,
            ]),
            Text::Any,
            ANY_LAST,
            ANY_PEND,
            Out::Is(None),
            &["LIBRARY: connectivity, data farm and data advisory notices concern no order"],
        ),
    ];

    for row in &mut rows {
        row.gap = matches!(
            row.name,
            "201 on a working order with nothing pending" | "135"
        );
    }
    rows
}

const TEXT_1104: &str = "Pending to create 2 orders: 55, 57";
const TEXT_200: &str = "No security definition has been found for the request";
const TEXT_110: &str =
    "The price does not conform to the minimum price variation for this contract.";
const TEXT_10244: &str = "Cash Quantity cannot be used for this order";
const TEXT_10317: &str = "The Cash Quantity size of 0.229 does not conform to minimum variation of 0.01 for this contract";
const TEXT_103_NEW: &str = "Duplicate order id: 1";
const TEXT_103_CHANGE: &str = "Duplicate order id: 1";
const TEXT_461: &str =
    "BUY 150 700 SEHK @ 320.00: Order size 150 is not correct; it should be a multiple of 100";
const TEXT_10311: &str = "This order will be directly routed to TSEJ. Direct routed orders may result in higher trade fees. Restriction is specified in Precautionary Settings of Global Configuration/API.";
const TEXT_201_INVALID_PRICE: &str = "Order rejected - reason:Invalid Price";
const TEXT_201_TOO_LARGE: &str = "Your order is too large";
const TEXT_201_FILLED: &str = "Order rejected - reason:Order is already filled";
const TEXT_321_SIZE: &str =
    "Error validating request.-'v' : cause - The size value cannot be zero:";
const TEXT_321_VOL: &str = "Cannot set VOL attribute on non-VOL order";
const TEXT_104: &str = "Cannot modify a filled order.";
const TEXT_105: &str = "Order being modified does not match original order.";
const TEXT_329: &str = "Order modify failed. Cannot change to the new order type.STP";
const TEXT_434: &str = "The order size cannot be zero.";
const TEXT_10067: &str =
    "Stop price must be changed together with the trailing amount for a trailing order";
const TEXT_10241: &str =
    "Order Quantity is expressed in monetary terms. Modification is not supported via API.";
const TEXT_355: &str = "Order size does not conform to market rule.";
const TEXT_10242: &str = "Fractional-sized order cannot be modified via API.";
const TEXT_202_DISCARDED: &str = "Order Canceled - reason:Order was discarded.";
const TEXT_202_EMPTY: &str = "Order Canceled - reason:";
const TEXT_202_CAPITALIZED: &str = "Order Canceled - reason:Order Was Discarded.";
const TEXT_202_NO_REASON: &str = "Order Canceled";
const TEXT_202_OTHER: &str = "Order Canceled - reason:Cancelled by Trader";
const TEXT_10147: &str = "OrderId 52 that needs to be cancelled is not found.";
const TEXT_10148_IN_FLIGHT: &str =
    "OrderId 5 that needs to be cancelled cannot be cancelled, state: PendingCancel.";
const TEXT_10148_NO_SPACE: &str =
    "OrderId 5 that needs to be cancelled cannot be cancelled, state:PendingCancel.";
const TEXT_10148_LONGER: &str =
    "OrderId 5 that needs to be cancelled cannot be cancelled, state: PendingCancelled.";
const TEXT_10148_FILLED: &str =
    "OrderId 1 that needs to be cancelled cannot be cancelled, state: Filled.";
const TEXT_10148_CANCELLED: &str =
    "OrderId 1 that needs to be cancelled cannot be cancelled, state: Cancelled.";
const TEXT_10148_SUBMITTED: &str =
    "OrderId 1 that needs to be cancelled cannot be cancelled, state: Submitted.";
const TEXT_10148_UNKNOWN: &str =
    "OrderId 1 that needs to be cancelled cannot be cancelled, state: Frozen.";
const TEXT_10148_NONE: &str = "Order 1 cannot be cancelled.";
const TEXT_161: &str =
    "Cancel attempted when order is not in a cancellable state.  Order permId =1567012359";
const TEXT_10363_PLACE: &str = "Non-ASCII symbol in field PlaceOrderRequest.order.extOperator";
const TEXT_399_WARNING: &str =
    "Warning: Your order will not be placed at the exchange until 2026-11-25 09:30:00 Hongkong";
const TEXT_399_INDENTED: &str = "Order Message:\n  Warning: your order will be held";
const TEXT_399_CASH: &str = "Order Message: SELL 1,000 USD EUR.USD Forex Warning: ... below the EUR 20000 IdealPro minimum ...";
const TEXT_10349: &str = "Order TIF was set to DAY based on order preset.";
const TEXT_2109: &str = "Order Event Warning:Attribute 'Outside Regular Trading Hours' is ignored based on the order type and destination. PlaceOrder is now being processed.";
const TEXT_404: &str = "Order held while securities are located.";
const TEXT_135: &str = "Can't find order with id =5";
const TEXT_388: &str = "Order size 1 is smaller than the minimum required size of 100.";
const TEXT_388_MODIFY: &str = "Order size 50 is smaller than the minimum required size of 100.";
const TEXT_10243: &str = "Fractional-sized order cannot be placed via API. Please use desktop version to place this order.";
const TEXT_10318: &str = "This order doesn't support fractional quantity trading";
const TEXT_320: &str = "Server error when reading an API client request.";

/// Every code the rows list, with the texts that tell its rows apart and their near misses, then
/// a sample of codes no row lists: one in the order-rejection range, one error, and one of each
/// category no order notice belongs to.
fn inputs() -> Vec<(i32, &'static str)> {
    vec![
        (1104, TEXT_1104),
        (200, TEXT_200),
        (110, TEXT_110),
        (10244, TEXT_10244),
        (10317, TEXT_10317),
        (103, TEXT_103_NEW),
        (103, TEXT_103_CHANGE),
        (461, TEXT_461),
        (10311, TEXT_10311),
        (201, TEXT_201_INVALID_PRICE),
        (321, TEXT_321_SIZE),
        (104, TEXT_104),
        (105, TEXT_105),
        (329, TEXT_329),
        (434, TEXT_434),
        (10067, TEXT_10067),
        (10241, TEXT_10241),
        (355, TEXT_355),
        (10242, TEXT_10242),
        (202, TEXT_202_DISCARDED),
        (202, TEXT_202_EMPTY),
        (202, TEXT_202_CAPITALIZED),
        (202, TEXT_202_NO_REASON),
        (202, TEXT_202_OTHER),
        (10147, TEXT_10147),
        (10148, TEXT_10148_IN_FLIGHT),
        (10148, TEXT_10148_NO_SPACE),
        (10148, TEXT_10148_LONGER),
        (10148, TEXT_10148_FILLED),
        (10148, TEXT_10148_CANCELLED),
        (10148, TEXT_10148_SUBMITTED),
        (10148, TEXT_10148_UNKNOWN),
        (10148, TEXT_10148_NONE),
        (161, TEXT_161),
        (10363, TEXT_10363_PLACE),
        (399, TEXT_399_WARNING),
        (399, TEXT_399_INDENTED),
        (399, TEXT_399_CASH),
        (10349, TEXT_10349),
        (2109, TEXT_2109),
        (404, TEXT_404),
        (135, TEXT_135),
        (388, TEXT_388),
        (388, TEXT_388_MODIFY),
        (10243, TEXT_10243),
        (10318, TEXT_10318),
        (320, TEXT_320),
        (10020, "A code no category lists"),
        (2104, "Market data farm connection is OK:usfarm"),
        (0, ""),
        (
            1100,
            "Connectivity between IBKR and Trader Workstation has been lost.",
        ),
        (354, "Requested market data is not subscribed."),
        (
            10167,
            "Requested market data is not subscribed. Displaying delayed market data.",
        ),
    ]
}

const STATUS_KINDS: [&str; 10] = [
    "ApiPending",
    "PendingSubmit",
    "PendingCancel",
    "PreSubmitted",
    "Submitted",
    "ApiCancelled",
    "Cancelled",
    "Filled",
    "Inactive",
    "Frozen",
];

/// Every status value, and none, that a context can hold.
fn last_statuses() -> Vec<Option<OrderStatusKind>> {
    let mut all = vec![None];
    all.extend(
        STATUS_KINDS
            .iter()
            .map(|kind| Some(kind.parse::<OrderStatusKind>().unwrap())),
    );
    all
}

fn pending_requests() -> [Option<OrderRequest>; 4] {
    [
        None,
        Some(OrderRequest::Place),
        Some(OrderRequest::Modify),
        Some(OrderRequest::Cancel),
    ]
}

fn last_class(last: Option<&OrderStatusKind>) -> Last {
    match last {
        None => Last::None,
        Some(OrderStatusKind::ApiPending) => Last::ApiPending,
        Some(
            OrderStatusKind::PendingSubmit
            | OrderStatusKind::PreSubmitted
            | OrderStatusKind::Submitted,
        ) => Last::Working,
        Some(OrderStatusKind::PendingCancel) => Last::PendingCancel,
        Some(OrderStatusKind::Filled) => Last::Filled,
        Some(OrderStatusKind::Cancelled) => Last::Cancelled,
        Some(OrderStatusKind::Inactive) => Last::Inactive,
        Some(OrderStatusKind::ApiCancelled | OrderStatusKind::Unknown(_)) => Last::Other,
    }
}

fn pend_class(pending: Option<OrderRequest>) -> Pend {
    match pending {
        None => Pend::None,
        Some(OrderRequest::Place) => Pend::Place,
        Some(OrderRequest::Modify) => Pend::Modify,
        Some(OrderRequest::Cancel) => Pend::Cancel,
    }
}

impl Row {
    fn covers(&self, code: i32, text: &str, last: Last, pending: Pend) -> bool {
        let who = match &self.which {
            Which::Codes(codes) => codes.contains(&code),
            Which::Listed => true,
            Which::Category(categories) => categories.contains(&test_notice(code, text).category()),
        };
        let text_ok = match &self.text {
            Text::Any => true,
            Text::When(_, predicate) => predicate(text),
        };
        who && text_ok && self.last.contains(&last) && self.pending.contains(&pending)
    }

    fn meaning(&self, text: &str) -> Option<OrderMeaning> {
        match &self.out {
            Out::Is(meaning) => meaning.clone(),
            Out::InState => Some(in_state(
                state_word(text).map(|word| word.parse::<OrderStatusKind>().unwrap()),
            )),
        }
    }
}

/// The rows that cover a combination: the rows of its code, or, when none does, the row for a
/// listed code, or, for a code no row lists, the rows of its category.
fn covering<'a>(rows: &'a [Row], code: i32, text: &str, last: Last, pending: Pend) -> Vec<&'a Row> {
    let hit = |keep: &dyn Fn(&Which) -> bool| {
        rows.iter()
            .filter(|row| keep(&row.which) && row.covers(code, text, last, pending))
            .collect::<Vec<_>>()
    };
    let by_code = hit(&|which| matches!(which, Which::Codes(_)));
    if !by_code.is_empty() {
        return by_code;
    }
    let listed = rows
        .iter()
        .any(|row| matches!(&row.which, Which::Codes(codes) if codes.contains(&code)));
    if listed {
        hit(&|which| matches!(which, Which::Listed))
    } else {
        hit(&|which| matches!(which, Which::Category(_)))
    }
}

fn status(kind: &OrderStatusKind) -> OrderStatus {
    OrderStatus {
        status: kind.clone(),
        ..Default::default()
    }
}

fn meaning_of(
    code: i32,
    text: &str,
    last: Option<&OrderStatusKind>,
    pending: Option<OrderRequest>,
) -> Option<OrderMeaning> {
    let last = last.map(status);
    let notice = test_notice(code, text);
    let context = OrderContext {
        last_status: last.as_ref(),
        pending,
    };
    order_meaning(OrderFrame::Notice(&notice), &context)
}

#[rstest]
fn every_code_and_context_meets_exactly_one_row() {
    let rows = rows();
    let mut combinations = 0;

    for (code, text) in inputs() {
        for last in last_statuses() {
            for pending in pending_requests() {
                let covering = covering(
                    &rows,
                    code,
                    text,
                    last_class(last.as_ref()),
                    pend_class(pending),
                );
                let names: Vec<_> = covering.iter().map(|row| row.name).collect();
                assert_eq!(
                    covering.len(),
                    1,
                    "{code} {text:?}, last {last:?}, pending {pending:?}: rows {names:?}"
                );
                take_gaps();
                let meaning = meaning_of(code, text, last.as_ref(), pending);
                let gaps = take_gaps();
                assert_eq!(
                    meaning,
                    covering[0].meaning(text),
                    "{code} {text:?}, last {last:?}, pending {pending:?}: row {:?}",
                    covering[0].name
                );
                assert_eq!(
                    !gaps.is_empty(),
                    covering[0].gap,
                    "{code} {text:?}, last {last:?}, pending {pending:?}: gaps {gaps:?}"
                );
                combinations += 1;
            }
        }
    }
    assert_eq!(combinations, inputs().len() * 11 * 4);
}

#[rstest]
fn a_row_with_no_recording_logs_a_spec_gap() {
    take_gaps();
    let working = status(&OrderStatusKind::Submitted);
    let notice = test_notice(201, TEXT_201_INVALID_PRICE);
    let context = OrderContext {
        last_status: Some(&working),
        pending: None,
    };

    order_meaning(OrderFrame::Notice(&notice), &context);

    assert_eq!(
        take_gaps(),
        [
            "spec gap: order frames: state last status Submitted, pending none, event [201] Order rejected - reason:Invalid Price"
        ]
    );
}

#[rstest]
fn a_text_that_nearly_matches_a_predicate_is_unsettled() {
    use OrderRequest::{Cancel, Place};
    let cancelled_status = OrderStatusKind::Cancelled;
    let submitted = OrderStatusKind::Submitted;
    let none = OrderStatusKind::ApiPending;

    for (code, text, last, pending, expected) in [
        (
            202,
            TEXT_202_CAPITALIZED,
            Some(&cancelled_status),
            None,
            cancelled(true),
        ),
        (
            202,
            TEXT_202_NO_REASON,
            Some(&cancelled_status),
            None,
            OrderMeaning::Unsettled,
        ),
        (
            202,
            TEXT_202_OTHER,
            Some(&cancelled_status),
            None,
            OrderMeaning::Unsettled,
        ),
        (
            10148,
            TEXT_10148_NO_SPACE,
            Some(&submitted),
            Some(Cancel),
            OrderMeaning::Unsettled,
        ),
        (
            10148,
            TEXT_10148_LONGER,
            Some(&submitted),
            Some(Cancel),
            in_state(Some(OrderStatusKind::Unknown(
                "PendingCancelled".to_string(),
            ))),
        ),
        (
            10148,
            TEXT_10148_SUBMITTED,
            Some(&submitted),
            Some(Cancel),
            OrderMeaning::Unsettled,
        ),
        (
            10148,
            TEXT_10148_NONE,
            Some(&submitted),
            Some(Cancel),
            in_state(None),
        ),
        (
            399,
            TEXT_399_CASH,
            None,
            Some(Place),
            OrderMeaning::Unsettled,
        ),
        (
            399,
            TEXT_399_INDENTED,
            None,
            Some(Place),
            OrderMeaning::Advisory,
        ),
        (
            404,
            TEXT_404,
            Some(&none),
            Some(Place),
            working(Some(Hold::Locate)),
        ),
        (
            404,
            TEXT_404,
            Some(&cancelled_status),
            Some(Place),
            working(Some(Hold::Locate)),
        ),
    ] {
        assert_eq!(
            meaning_of(code, text, last, pending),
            Some(expected),
            "{code} {text:?}"
        );
    }
}

#[rstest]
fn the_contexts_cover_every_class_and_every_pending_request() {
    let last: Vec<_> = last_statuses()
        .iter()
        .map(|last| last_class(last.as_ref()))
        .collect();
    let pending: Vec<_> = pending_requests()
        .iter()
        .map(|pending| pend_class(*pending))
        .collect();

    assert_eq!(
        ANY_LAST.iter().filter(|class| last.contains(class)).count(),
        8
    );
    assert_eq!(
        ANY_PEND
            .iter()
            .filter(|class| pending.contains(class))
            .count(),
        4
    );
    assert_eq!(last.len(), 11);
}

#[rstest]
fn the_inputs_include_every_notice_category() {
    let categories: Vec<_> = inputs()
        .iter()
        .map(|(code, text)| test_notice(*code, *text).category())
        .collect();

    for category in [
        NoticeCategory::Cancellation,
        NoticeCategory::Warning,
        NoticeCategory::SystemMessage,
        NoticeCategory::OrderRejection,
        NoticeCategory::OrderChangeRejection,
        NoticeCategory::RequestError,
        NoticeCategory::DataAdvisory,
        NoticeCategory::Error,
    ] {
        assert!(
            categories.contains(&category),
            "no input of category {category:?}"
        );
    }
}

#[rstest]
fn every_listed_code_has_an_input() {
    let inputs = inputs();

    for row in rows() {
        if let Which::Codes(codes) = row.which {
            for code in codes {
                assert!(
                    inputs.iter().any(|(input, _)| input == code),
                    "{}: no input for code {code}",
                    row.name
                );
            }
        }
    }
}

/// A hand-written case for each row: the notice, whether TWS sent that text, the last status,
/// the pending request, and the meaning.
type Example = (
    &'static str,
    i32,
    &'static str,
    bool,
    Option<OrderStatusKind>,
    Option<OrderRequest>,
    Option<OrderMeaning>,
);

fn examples() -> Vec<Example> {
    use OrderRequest::{Cancel, Modify, Place};
    use OrderStatusKind::{ApiPending, Cancelled, Filled, Inactive, Submitted};
    let unsettled = Some(OrderMeaning::Unsettled);
    vec![
        (
            "1104 before any status",
            1104,
            TEXT_1104,
            true,
            None,
            Some(Place),
            Some(OrderMeaning::AwaitingCreation),
        ),
        (
            "1104 after ApiPending",
            1104,
            TEXT_1104,
            true,
            Some(ApiPending),
            None,
            Some(OrderMeaning::AwaitingCreation),
        ),
        (
            "200 before creation",
            200,
            TEXT_200,
            true,
            None,
            Some(Place),
            Some(rejected(false)),
        ),
        (
            "refused at entry",
            110,
            TEXT_110,
            true,
            None,
            Some(Place),
            Some(rejected(false)),
        ),
        (
            "refused at entry, lot size and fractional quantity",
            388,
            TEXT_388,
            false,
            None,
            Some(Place),
            Some(rejected(false)),
        ),
        (
            "388 on a change to a working order",
            388,
            TEXT_388_MODIFY,
            false,
            Some(Submitted),
            Some(Modify),
            Some(modify_refused(false)),
        ),
        (
            "duplicate id on a new order",
            103,
            TEXT_103_NEW,
            true,
            None,
            Some(Place),
            Some(rejected(false)),
        ),
        (
            "duplicate id on a change",
            103,
            TEXT_103_CHANGE,
            true,
            None,
            Some(Modify),
            Some(modify_refused(false)),
        ),
        (
            "discarded at entry",
            461,
            TEXT_461,
            true,
            None,
            Some(Place),
            Some(rejected(true)),
        ),
        (
            "201 after Inactive",
            201,
            TEXT_201_TOO_LARGE,
            true,
            Some(Inactive),
            None,
            Some(rejected(true)),
        ),
        (
            "201 or 321 on a change to a working order",
            321,
            TEXT_321_SIZE,
            true,
            Some(Submitted),
            Some(Modify),
            Some(modify_refused(false)),
        ),
        (
            "201 after Filled",
            201,
            TEXT_201_FILLED,
            true,
            Some(Filled),
            Some(Modify),
            Some(modify_refused(true)),
        ),
        (
            "201 on a working order with nothing pending",
            201,
            TEXT_201_INVALID_PRICE,
            false,
            Some(Submitted),
            None,
            unsettled.clone(),
        ),
        (
            "201 before any status",
            201,
            TEXT_201_INVALID_PRICE,
            false,
            None,
            Some(Place),
            Some(rejected(true)),
        ),
        (
            "321 on a new order (IB Gateway)",
            321,
            TEXT_321_VOL,
            true,
            None,
            Some(Place),
            Some(rejected(false)),
        ),
        (
            "104 on a change",
            104,
            TEXT_104,
            true,
            Some(Cancelled),
            Some(Modify),
            Some(modify_refused(true)),
        ),
        (
            "104 on a change of an Inactive order",
            104,
            TEXT_104,
            false,
            Some(Inactive),
            Some(Modify),
            Some(modify_refused(true)),
        ),
        (
            "change refused, order working",
            329,
            TEXT_329,
            true,
            Some(Submitted),
            Some(Modify),
            Some(modify_refused(false)),
        ),
        (
            "change refused under request id 0",
            355,
            TEXT_355,
            true,
            Some(Submitted),
            Some(Modify),
            Some(modify_refused(false)),
        ),
        (
            "change refused under request id 0, 10318",
            10318,
            TEXT_10318,
            true,
            Some(Submitted),
            Some(Modify),
            Some(modify_refused(false)),
        ),
        (
            "202 with a discard",
            202,
            TEXT_202_DISCARDED,
            true,
            Some(Cancelled),
            None,
            Some(cancelled(true)),
        ),
        (
            "202 with an empty reason",
            202,
            TEXT_202_EMPTY,
            true,
            Some(Cancelled),
            None,
            Some(cancelled(false)),
        ),
        (
            "10147 for an order TWS never created",
            10147,
            TEXT_10147,
            true,
            None,
            Some(Cancel),
            Some(refused(CancelReply::NotFound)),
        ),
        (
            "10147 after a status",
            10147,
            TEXT_10147,
            false,
            Some(Filled),
            Some(Cancel),
            Some(refused(CancelReply::NotFound)),
        ),
        (
            "10148 for a cancel in flight",
            10148,
            TEXT_10148_IN_FLIGHT,
            true,
            Some(Submitted),
            Some(Cancel),
            Some(OrderMeaning::CancelInFlight),
        ),
        (
            "10148 for a filled order",
            10148,
            TEXT_10148_FILLED,
            true,
            Some(Filled),
            Some(Cancel),
            Some(in_state(Some(Filled))),
        ),
        (
            "10148 for a filled order, no status known",
            10148,
            TEXT_10148_FILLED,
            false,
            None,
            Some(Cancel),
            Some(in_state(Some(Filled))),
        ),
        (
            "10148 for a cancelled order",
            10148,
            TEXT_10148_CANCELLED,
            true,
            Some(Cancelled),
            Some(Cancel),
            Some(in_state(Some(Cancelled))),
        ),
        (
            "10148 with an unknown or missing state",
            10148,
            TEXT_10148_UNKNOWN,
            false,
            Some(Submitted),
            Some(Cancel),
            Some(in_state(Some(OrderStatusKind::Unknown(
                "Frozen".to_string(),
            )))),
        ),
        (
            "161 after Cancelled",
            161,
            TEXT_161,
            true,
            Some(Cancelled),
            None,
            Some(cancelled(true)),
        ),
        (
            "399 with a Warning line",
            399,
            TEXT_399_WARNING,
            true,
            None,
            Some(Place),
            Some(OrderMeaning::Advisory),
        ),
        (
            "399 otherwise",
            399,
            TEXT_399_CASH,
            true,
            None,
            Some(Place),
            unsettled.clone(),
        ),
        (
            "10349 on an exercise_options request",
            10349,
            TEXT_10349,
            true,
            None,
            Some(Place),
            Some(OrderMeaning::Advisory),
        ),
        (
            "2109",
            2109,
            TEXT_2109,
            true,
            None,
            Some(Place),
            Some(OrderMeaning::Advisory),
        ),
        (
            "404",
            404,
            TEXT_404,
            true,
            None,
            Some(Place),
            Some(working(Some(Hold::Locate))),
        ),
        (
            "135",
            135,
            TEXT_135,
            false,
            None,
            Some(Cancel),
            unsettled.clone(),
        ),
        (
            "a listed code in another context",
            201,
            TEXT_201_INVALID_PRICE,
            false,
            Some(Submitted),
            Some(Place),
            unsettled.clone(),
        ),
        (
            "another code of the order or error categories",
            320,
            TEXT_320,
            false,
            None,
            Some(Place),
            unsettled,
        ),
        (
            "another code of no order category",
            2104,
            "Market data farm connection is OK:usfarm",
            false,
            None,
            Some(Place),
            None,
        ),
    ]
}

/// Each example is the only one for its row, falls under that row, and gets the meaning
/// written out by hand.
#[rstest]
fn each_row_has_an_example_that_the_function_answers() {
    let rows = rows();
    let examples = examples();
    for row in &rows {
        let named = examples
            .iter()
            .filter(|example| example.0 == row.name)
            .count();
        assert_eq!(named, 1, "{}: examples", row.name);
    }

    for (name, code, text, _, last, pending, expected) in examples {
        let covering = covering(
            &rows,
            code,
            text,
            last_class(last.as_ref()),
            pend_class(pending),
        );
        assert_eq!(
            covering.iter().map(|row| row.name).collect::<Vec<_>>(),
            [name],
            "{code} {text:?}"
        );
        assert_eq!(
            meaning_of(code, text, last.as_ref(), pending),
            expected,
            "{name}"
        );
    }
}

/// Each row cites evidence, and a text marked as sent by TWS is recorded under one of the
/// headings its row cites.
#[rstest]
fn rows_cite_evidence() {
    let rows = rows();
    for row in &rows {
        spec_evidence::check(MEANINGS, row.name, row.evidence);
    }

    for (name, _, text, recorded, _, _, _) in examples() {
        if recorded {
            let row = rows.iter().find(|row| row.name == name).unwrap();
            spec_evidence::check_recorded(name, text, row.evidence);
        }
    }
}

fn last_cell(last: &[Last]) -> String {
    if last == ANY_LAST {
        return "any".to_string();
    }
    last.iter()
        .map(|class| match class {
            Last::None => "none".to_string(),
            Last::ApiPending => "`ApiPending`".to_string(),
            Last::Working => "working".to_string(),
            Last::PendingCancel => "`PendingCancel`".to_string(),
            Last::Filled => "`Filled`".to_string(),
            Last::Cancelled => "`Cancelled`".to_string(),
            Last::Inactive => "`Inactive`".to_string(),
            Last::Other => "`ApiCancelled` or unknown".to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn pending_cell(pending: &[Pend]) -> String {
    if pending == ANY_PEND {
        return "any".to_string();
    }
    pending
        .iter()
        .map(|class| match class {
            Pend::None => "none".to_string(),
            Pend::Place => "`Place`".to_string(),
            Pend::Modify => "`Modify`".to_string(),
            Pend::Cancel => "`Cancel`".to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[rstest]
fn meanings_file_mirrors_the_notice_table() {
    let mut table = String::from(
        "| Row | Notice | Text | Last status | Pending | Meaning | Evidence |\n| --- | --- | --- | --- | --- | --- | --- |\n",
    );

    for row in rows() {
        let notice = match &row.which {
            Which::Codes(codes) => codes
                .iter()
                .map(i32::to_string)
                .collect::<Vec<_>>()
                .join(", "),
            Which::Listed => "a code of a row above".to_string(),
            Which::Category(categories) => format!(
                "another code, category {}",
                categories
                    .iter()
                    .map(|category| format!("{category:?}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        let text = match &row.text {
            Text::Any => "any".to_string(),
            Text::When(shown, _) => (*shown).to_string(),
        };
        let meaning = match &row.out {
            Out::Is(None) => "none: not about an order".to_string(),
            Out::Is(Some(meaning)) => format!("`{meaning:?}`"),
            Out::InState => {
                "`CancelRefused(InState { state })`, the state the text names".to_string()
            }
        };
        table += &format!(
            "| {} | {notice} | {text} | {} | {} | {meaning} | {} |\n",
            row.name,
            last_cell(row.last),
            pending_cell(row.pending),
            spec_evidence::cell(row.evidence)
        );
    }
    spec_evidence::assert_mirrored(MEANINGS, "order frames, notices", &table);
}

#[rstest]
fn a_202_gets_the_discard_that_cancel_reply_reads() {
    let cancelled = status(&OrderStatusKind::Cancelled);
    let context = OrderContext {
        last_status: Some(&cancelled),
        pending: None,
    };

    for text in [TEXT_202_DISCARDED, TEXT_202_EMPTY, TEXT_202_CAPITALIZED] {
        let notice = test_notice(202, text);

        let meaning = order_meaning(OrderFrame::Notice(&notice), &context);

        assert_eq!(
            meaning.map(|meaning| refused_or_cancelled(&meaning)),
            Some(notice.cancel_reply()),
            "{text:?}"
        );
    }
}

// A modify hidden behind a pending cancel is refused by 104, 201, and 388 while the order works.
// With a `PendingCancel` status the order does not work, so the notice stays unsettled and the
// caller reads the order lists
#[rstest]
#[case::code_104(104, OrderStatusKind::PreSubmitted, Some(OrderRequest::Cancel), true)]
#[case::code_201(201, OrderStatusKind::Submitted, Some(OrderRequest::Cancel), true)]
#[case::code_388(388, OrderStatusKind::PreSubmitted, Some(OrderRequest::Cancel), true)]
#[case::code_104_submitted(104, OrderStatusKind::Submitted, Some(OrderRequest::Cancel), true)]
#[case::code_104_pending_submit(
    104,
    OrderStatusKind::PendingSubmit,
    Some(OrderRequest::Cancel),
    true
)]
#[case::code_388_submitted(388, OrderStatusKind::Submitted, Some(OrderRequest::Cancel), true)]
#[case::code_388_pending_submit(
    388,
    OrderStatusKind::PendingSubmit,
    Some(OrderRequest::Cancel),
    true
)]
#[case::pending_cancel_104(104, OrderStatusKind::PendingCancel, Some(OrderRequest::Cancel), false)]
#[case::pending_cancel_388(388, OrderStatusKind::PendingCancel, Some(OrderRequest::Cancel), false)]
#[case::code_105(105, OrderStatusKind::PreSubmitted, Some(OrderRequest::Cancel), false)]
#[case::inactive(388, OrderStatusKind::Inactive, Some(OrderRequest::Cancel), false)]
#[case::modify_pending(388, OrderStatusKind::PreSubmitted, Some(OrderRequest::Modify), false)]
#[case::nothing_pending(388, OrderStatusKind::PreSubmitted, None, false)]
fn modify_under_cancel_is_refused_by_listed_codes_of_a_working_order(
    #[case] code: i32,
    #[case] last: OrderStatusKind,
    #[case] pending: Option<OrderRequest>,
    #[case] expected: bool,
) {
    let last = status(&last);
    let notice = test_notice(code, "refusal");

    let refused = refuses_modify_under_cancel(
        &notice,
        &OrderContext {
            last_status: Some(&last),
            pending,
        },
    );

    assert_eq!(refused, expected);
}

fn refused_or_cancelled(meaning: &OrderMeaning) -> Option<CancelReply> {
    match meaning {
        OrderMeaning::Cancelled { discarded } => Some(CancelReply::Cancelled {
            discarded: *discarded,
        }),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    ApiPending,
    PendingSubmit,
    PendingCancel,
    PreSubmitted,
    Submitted,
    ApiCancelled,
    Cancelled,
    Filled,
    Inactive,
    Unknown,
}

const KINDS: [Kind; 10] = [
    Kind::ApiPending,
    Kind::PendingSubmit,
    Kind::PendingCancel,
    Kind::PreSubmitted,
    Kind::Submitted,
    Kind::ApiCancelled,
    Kind::Cancelled,
    Kind::Filled,
    Kind::Inactive,
    Kind::Unknown,
];

/// The classes of `why_held` the rows tell apart: empty, "trigger", "locate", "child", or another
/// text. TWS can send several reasons; a text must match a recorded value whole to count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Why {
    Empty,
    Trigger,
    Locate,
    Child,
    Other,
}

const ANY_WHY: &[Why] = &[
    Why::Empty,
    Why::Trigger,
    Why::Locate,
    Why::Child,
    Why::Other,
];
const EMPTY: &[Why] = &[Why::Empty];

/// Every `why_held` text the tests send, with its class: the recorded values, and near misses.
const WHY_INPUTS: [(Why, &str); 8] = [
    (Why::Empty, ""),
    (Why::Trigger, "trigger"),
    (Why::Locate, "locate"),
    (Why::Child, "child"),
    (Why::Other, "waiting"),
    (Why::Other, "Trigger"),
    (Why::Other, "trigger,locate"),
    (Why::Other, " child"),
];

fn why_text(why: Why) -> &'static str {
    WHY_INPUTS
        .iter()
        .find(|(class, _)| *class == why)
        .map(|(_, text)| *text)
        .unwrap()
}

/// Whether anything filled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fill {
    Zero,
    Some,
}

const ANY_FILL: &[Fill] = &[Fill::Zero, Fill::Some];
const ZERO: &[Fill] = &[Fill::Zero];

struct StatusRow {
    name: &'static str,
    kinds: &'static [Kind],
    why: &'static [Why],
    fill: &'static [Fill],
    last: &'static [Last],
    pending: &'static [Pend],
    meaning: OrderMeaning,
    evidence: &'static [&'static str],
}

#[allow(clippy::too_many_arguments)]
fn status_row(
    name: &'static str,
    kinds: &'static [Kind],
    why: &'static [Why],
    fill: &'static [Fill],
    last: &'static [Last],
    pending: &'static [Pend],
    meaning: OrderMeaning,
    evidence: &'static [&'static str],
) -> StatusRow {
    StatusRow {
        name,
        kinds,
        why,
        fill,
        last,
        pending,
        meaning,
        evidence,
    }
}

const FALLBACK: &str = "another combination";

fn status_rows() -> Vec<StatusRow> {
    use Kind::*;
    const UNACKNOWLEDGED_OR_WORKING: &[Last] = &[Last::None, Last::ApiPending, Last::Working];
    vec![
        status_row(
            "ApiPending",
            &[ApiPending],
            EMPTY,
            ZERO,
            NO_STATUS,
            PLACE,
            OrderMeaning::AwaitingCreation,
            &[NAMES_1104],
        ),
        status_row(
            "PendingSubmit, first status",
            &[PendingSubmit],
            EMPTY,
            ZERO,
            NO_STATUS,
            PLACE,
            working(Some(Hold::Unacknowledged)),
            &[OPTION_ACK],
        ),
        status_row(
            "PendingSubmit after a change",
            &[PendingSubmit],
            EMPTY,
            ANY_FILL,
            WORKING,
            MODIFY,
            working(Some(Hold::Unacknowledged)),
            &[REFUSED_MODIFIES],
        ),
        status_row(
            "PreSubmitted or Submitted, first status",
            &[PreSubmitted, Submitted],
            EMPTY,
            ANY_FILL,
            NO_STATUS,
            NONE_OR_PLACE,
            working(None),
            &[FILL_OVERTAKES_CANCEL, NON_US, WHY_HELD, CASH_QUANTITY],
        ),
        status_row(
            "PreSubmitted or Submitted after a status",
            &[PreSubmitted, Submitted],
            EMPTY,
            ANY_FILL,
            WORKING,
            NONE_OR_MODIFY,
            working(None),
            &[NON_US, REFUSED_MODIFIES, ACCEPTED_MODIFY, CASH_QUANTITY],
        ),
        status_row(
            "PreSubmitted or Submitted after ApiPending",
            &[PreSubmitted, Submitted],
            EMPTY,
            ZERO,
            API_PENDING,
            NO_REQUEST,
            working(None),
            &[NAMES_1104, ASSUMED_RESTORE],
        ),
        status_row(
            "PreSubmitted, trigger, first status",
            &[PreSubmitted],
            &[Why::Trigger],
            ZERO,
            NO_STATUS,
            NONE_OR_PLACE,
            working(Some(Hold::Trigger)),
            &[WHY_HELD],
        ),
        status_row(
            "PreSubmitted, trigger, after a status",
            &[PreSubmitted],
            &[Why::Trigger],
            ZERO,
            WORKING,
            NO_REQUEST,
            working(Some(Hold::Trigger)),
            &[WHY_HELD],
        ),
        status_row(
            "PreSubmitted, trigger, change pending",
            &[PreSubmitted],
            &[Why::Trigger],
            ZERO,
            WORKING,
            MODIFY,
            working(Some(Hold::Trigger)),
            &[ASSUMED_MODIFY_ACCEPTED],
        ),
        status_row(
            "PreSubmitted, child",
            &[PreSubmitted],
            &[Why::Child],
            ZERO,
            NO_STATUS,
            PLACE,
            working(Some(Hold::Child)),
            &[BRACKET_CHILD],
        ),
        status_row(
            "PendingCancel after a status",
            &[PendingCancel],
            EMPTY,
            ANY_FILL,
            WORKING,
            NONE_OR_CANCEL,
            OrderMeaning::CancelInFlight,
            &[OPTION_ACK, CASH_QUANTITY, OCA],
        ),
        status_row(
            "PendingCancel after a status, change pending",
            &[PendingCancel],
            EMPTY,
            ANY_FILL,
            WORKING,
            MODIFY,
            OrderMeaning::CancelInFlight,
            &[ASSUMED_MODIFY_ACCEPTED],
        ),
        status_row(
            "PendingCancel, first status",
            &[PendingCancel],
            EMPTY,
            ANY_FILL,
            NO_STATUS,
            CANCEL,
            OrderMeaning::CancelInFlight,
            &[FILL_OVERTAKES_CANCEL],
        ),
        status_row(
            "Filled from working",
            &[Filled],
            EMPTY,
            &[Fill::Some],
            WORKING,
            NONE_OR_MODIFY,
            OrderMeaning::Filled,
            &[
                REFUSED_MODIFIES,
                EXERCISE_REPLIES,
                COMMISSION,
                COMPLETED_TOTAL,
                CASH_QUANTITY,
            ],
        ),
        status_row(
            "Filled from working, cancel pending",
            &[Filled],
            EMPTY,
            &[Fill::Some],
            WORKING,
            CANCEL,
            OrderMeaning::Filled,
            &[FILL_OVERTAKES_CANCEL],
        ),
        status_row(
            "Filled from PendingCancel",
            &[Filled],
            EMPTY,
            &[Fill::Some],
            PENDING_CANCEL,
            NONE_OR_CANCEL,
            OrderMeaning::Filled,
            &[FILL_OVERTAKES_CANCEL, CASH_QUANTITY],
        ),
        status_row(
            "Filled from PendingCancel, change pending",
            &[Filled],
            EMPTY,
            &[Fill::Some],
            PENDING_CANCEL,
            MODIFY,
            OrderMeaning::Filled,
            &[ASSUMED_MODIFY_ACCEPTED],
        ),
        status_row(
            "Cancelled from working",
            &[Cancelled],
            EMPTY,
            ANY_FILL,
            WORKING,
            CANCEL,
            cancelled(false),
            &[CANCEL_REPLIES, REFUSED_MODIFIES],
        ),
        status_row(
            "Cancelled from PendingCancel",
            &[Cancelled],
            EMPTY,
            ANY_FILL,
            PENDING_CANCEL,
            NONE_OR_CANCEL,
            cancelled(false),
            &[OPTION_ACK, OCA],
        ),
        status_row(
            "Cancelled from PendingCancel, change pending",
            &[Cancelled],
            EMPTY,
            ANY_FILL,
            PENDING_CANCEL,
            MODIFY,
            cancelled(false),
            &[ASSUMED_MODIFY_ACCEPTED],
        ),
        status_row(
            "ApiCancelled",
            &[ApiCancelled],
            EMPTY,
            ZERO,
            NO_STATUS,
            CANCEL,
            cancelled(false),
            &[NEVER_ACKNOWLEDGED],
        ),
        status_row(
            "Inactive, first status",
            &[Inactive],
            EMPTY,
            ZERO,
            NO_STATUS,
            NONE_OR_PLACE,
            OrderMeaning::Inactive,
            &[REJECTED_201, OCA, EXERCISE_REPLIES],
        ),
        status_row(
            "Inactive after a status",
            &[Inactive],
            EMPTY,
            ZERO,
            WORKING,
            NO_REQUEST,
            OrderMeaning::Inactive,
            &[REJECTED_201],
        ),
        status_row(
            "Inactive, locate",
            &[Inactive],
            &[Why::Locate],
            ZERO,
            UNACKNOWLEDGED_OR_WORKING,
            ANY_PEND,
            working(Some(Hold::Locate)),
            &[ASSUMED_LOCATE],
        ),
        status_row(
            "Inactive after a refused modify",
            &[Inactive],
            EMPTY,
            ANY_FILL,
            WORKING,
            MODIFY,
            OrderMeaning::Unsettled,
            &[ASSUMED_INACTIVE_MODIFY],
        ),
        status_row(
            "a status ibapi does not model",
            &[Unknown],
            ANY_WHY,
            ANY_FILL,
            ANY_LAST,
            ANY_PEND,
            OrderMeaning::Unmodeled,
            &["LIBRARY: a status string this version of ibapi does not model"],
        ),
        status_row(
            FALLBACK,
            &KINDS,
            ANY_WHY,
            ANY_FILL,
            ANY_LAST,
            ANY_PEND,
            OrderMeaning::Unsettled,
            &[LIBRARY_NOT_RECORDED],
        ),
    ]
}

fn status_kind(kind: Kind) -> OrderStatusKind {
    match kind {
        Kind::ApiPending => OrderStatusKind::ApiPending,
        Kind::PendingSubmit => OrderStatusKind::PendingSubmit,
        Kind::PendingCancel => OrderStatusKind::PendingCancel,
        Kind::PreSubmitted => OrderStatusKind::PreSubmitted,
        Kind::Submitted => OrderStatusKind::Submitted,
        Kind::ApiCancelled => OrderStatusKind::ApiCancelled,
        Kind::Cancelled => OrderStatusKind::Cancelled,
        Kind::Filled => OrderStatusKind::Filled,
        Kind::Inactive => OrderStatusKind::Inactive,
        Kind::Unknown => OrderStatusKind::Unknown("Frozen".to_string()),
    }
}

fn fill_amount(fill: Fill) -> f64 {
    match fill {
        Fill::Zero => 0.0,
        Fill::Some => 100.0,
    }
}

fn status_input(kind: Kind, why: &str, fill: Fill) -> OrderStatus {
    OrderStatus {
        status: status_kind(kind),
        why_held: why.to_string(),
        filled: fill_amount(fill),
        remaining: 0.0,
        ..Default::default()
    }
}

impl StatusRow {
    fn covers(&self, kind: Kind, why: Why, fill: Fill, last: Last, pending: Pend) -> bool {
        self.kinds.contains(&kind)
            && self.why.contains(&why)
            && self.fill.contains(&fill)
            && self.last.contains(&last)
            && self.pending.contains(&pending)
    }
}

/// The rows that cover a combination: its specific rows, or, when none does, the fallback.
fn covering_status(
    rows: &[StatusRow],
    kind: Kind,
    why: Why,
    fill: Fill,
    last: Last,
    pending: Pend,
) -> Vec<&StatusRow> {
    let specific: Vec<_> = rows
        .iter()
        .filter(|row| row.name != FALLBACK && row.covers(kind, why, fill, last, pending))
        .collect();
    if specific.is_empty() {
        rows.iter().filter(|row| row.name == FALLBACK).collect()
    } else {
        specific
    }
}

fn frame_meaning(
    frame: OrderFrame<'_>,
    last: Option<&OrderStatusKind>,
    pending: Option<OrderRequest>,
) -> Option<OrderMeaning> {
    let last = last.map(status);
    let context = OrderContext {
        last_status: last.as_ref(),
        pending,
    };
    order_meaning(frame, &context)
}

fn status_meaning_of(
    status: &OrderStatus,
    last: Option<&OrderStatusKind>,
    pending: Option<OrderRequest>,
) -> Option<OrderMeaning> {
    frame_meaning(OrderFrame::Status(status), last, pending)
}

fn listed_frame(data: &OrderData, completed: bool) -> OrderFrame<'_> {
    if completed {
        OrderFrame::Completed(data)
    } else {
        OrderFrame::Open(data)
    }
}

// The variant says which reply a row is from: the same filled row is final in a completed-orders
// reply, and in an open-orders reply with no status known it settles nothing
#[rstest]
#[case::completed(true, OrderMeaning::Filled)]
#[case::open(false, OrderMeaning::Unsettled)]
fn the_variant_of_a_listed_row_names_its_reply(
    #[case] completed: bool,
    #[case] expected: OrderMeaning,
) {
    let data = OrderData {
        order: Order {
            filled_quantity: 1.0,
            ..Default::default()
        },
        order_state: OrderState {
            status: OrderStatusKind::Filled,
            ..Default::default()
        },
        ..Default::default()
    };

    let meaning = order_meaning(listed_frame(&data, completed), &OrderContext::default());

    assert_eq!(meaning, Some(expected));
}

#[rstest]
fn every_status_and_context_meets_exactly_one_row() {
    let rows = status_rows();
    let mut combinations = 0;

    for kind in KINDS {
        for (why, why_text) in WHY_INPUTS {
            for fill in ANY_FILL {
                for last in last_statuses() {
                    for pending in pending_requests() {
                        let covering = covering_status(
                            &rows,
                            kind,
                            why,
                            *fill,
                            last_class(last.as_ref()),
                            pend_class(pending),
                        );
                        let names: Vec<_> = covering.iter().map(|row| row.name).collect();
                        let case = format!(
                            "{kind:?} {why_text:?} {fill:?}, last {last:?}, pending {pending:?}"
                        );
                        assert_eq!(covering.len(), 1, "{case}: rows {names:?}");
                        take_gaps();
                        let meaning = status_meaning_of(
                            &status_input(kind, why_text, *fill),
                            last.as_ref(),
                            pending,
                        );
                        assert_eq!(
                            meaning,
                            Some(covering[0].meaning.clone()),
                            "{case}: row {:?}",
                            covering[0].name
                        );
                        assert_eq!(take_gaps(), Vec::<String>::new(), "{case}");
                        combinations += 1;
                    }
                }
            }
        }
    }
    assert_eq!(combinations, 10 * WHY_INPUTS.len() * 2 * 11 * 4);
}

/// A hand-written case for each status row: the status, its `why_held`, `filled`, the last
/// status, the pending request, and the meaning.
type StatusExample = (
    &'static str,
    OrderStatusKind,
    &'static str,
    f64,
    Option<OrderStatusKind>,
    Option<OrderRequest>,
    OrderMeaning,
);

fn status_examples() -> Vec<StatusExample> {
    use OrderRequest::{Cancel, Modify, Place};
    use OrderStatusKind::{
        ApiCancelled, ApiPending, Cancelled, Filled, Inactive, PendingCancel, PendingSubmit,
        PreSubmitted, Submitted,
    };
    vec![
        (
            "ApiPending",
            ApiPending,
            "",
            0.0,
            None,
            Some(Place),
            OrderMeaning::AwaitingCreation,
        ),
        (
            "PendingSubmit, first status",
            PendingSubmit,
            "",
            0.0,
            None,
            Some(Place),
            working(Some(Hold::Unacknowledged)),
        ),
        (
            "PendingSubmit after a change",
            PendingSubmit,
            "",
            100.0,
            Some(Submitted),
            Some(Modify),
            working(Some(Hold::Unacknowledged)),
        ),
        (
            "PreSubmitted or Submitted, first status",
            PreSubmitted,
            "",
            0.0,
            None,
            None,
            working(None),
        ),
        (
            "PreSubmitted or Submitted after a status",
            Submitted,
            "",
            100.0,
            Some(PreSubmitted),
            Some(Modify),
            working(None),
        ),
        (
            "PreSubmitted or Submitted after ApiPending",
            PreSubmitted,
            "",
            0.0,
            Some(ApiPending),
            None,
            working(None),
        ),
        (
            "PreSubmitted, trigger, first status",
            PreSubmitted,
            "trigger",
            0.0,
            None,
            Some(Place),
            working(Some(Hold::Trigger)),
        ),
        (
            "PreSubmitted, trigger, after a status",
            PreSubmitted,
            "trigger",
            0.0,
            Some(PreSubmitted),
            None,
            working(Some(Hold::Trigger)),
        ),
        (
            "PreSubmitted, trigger, change pending",
            PreSubmitted,
            "trigger",
            0.0,
            Some(PreSubmitted),
            Some(Modify),
            working(Some(Hold::Trigger)),
        ),
        (
            "PreSubmitted, child",
            PreSubmitted,
            "child",
            0.0,
            None,
            Some(Place),
            working(Some(Hold::Child)),
        ),
        (
            "PendingCancel after a status",
            PendingCancel,
            "",
            0.0,
            Some(Submitted),
            None,
            OrderMeaning::CancelInFlight,
        ),
        (
            "PendingCancel after a status, change pending",
            PendingCancel,
            "",
            0.0,
            Some(Submitted),
            Some(Modify),
            OrderMeaning::CancelInFlight,
        ),
        (
            "PendingCancel, first status",
            PendingCancel,
            "",
            0.0,
            None,
            Some(Cancel),
            OrderMeaning::CancelInFlight,
        ),
        (
            "Filled from working",
            Filled,
            "",
            100.0,
            Some(Submitted),
            None,
            OrderMeaning::Filled,
        ),
        (
            "Filled from working, cancel pending",
            Filled,
            "",
            1.0,
            Some(Submitted),
            Some(Cancel),
            OrderMeaning::Filled,
        ),
        (
            "Filled from PendingCancel",
            Filled,
            "",
            911.41,
            Some(PendingCancel),
            Some(Cancel),
            OrderMeaning::Filled,
        ),
        (
            "Filled from PendingCancel, change pending",
            Filled,
            "",
            100.0,
            Some(PendingCancel),
            Some(Modify),
            OrderMeaning::Filled,
        ),
        (
            "Cancelled from working",
            Cancelled,
            "",
            0.0,
            Some(PreSubmitted),
            Some(Cancel),
            cancelled(false),
        ),
        (
            "Cancelled from PendingCancel",
            Cancelled,
            "",
            0.0,
            Some(PendingCancel),
            None,
            cancelled(false),
        ),
        (
            "Cancelled from PendingCancel, change pending",
            Cancelled,
            "",
            0.0,
            Some(PendingCancel),
            Some(Modify),
            cancelled(false),
        ),
        (
            "ApiCancelled",
            ApiCancelled,
            "",
            0.0,
            None,
            Some(Cancel),
            cancelled(false),
        ),
        (
            "Inactive, first status",
            Inactive,
            "",
            0.0,
            None,
            None,
            OrderMeaning::Inactive,
        ),
        (
            "Inactive after a status",
            Inactive,
            "",
            0.0,
            Some(PreSubmitted),
            None,
            OrderMeaning::Inactive,
        ),
        (
            "Inactive, locate",
            Inactive,
            "locate",
            0.0,
            Some(Submitted),
            None,
            working(Some(Hold::Locate)),
        ),
        (
            "Inactive after a refused modify",
            Inactive,
            "",
            0.0,
            Some(Submitted),
            Some(Modify),
            OrderMeaning::Unsettled,
        ),
        (
            "a status ibapi does not model",
            OrderStatusKind::Unknown("Frozen".to_string()),
            "",
            0.0,
            None,
            None,
            OrderMeaning::Unmodeled,
        ),
        (
            FALLBACK,
            Inactive,
            "",
            100.0,
            Some(Submitted),
            Some(Place),
            OrderMeaning::Unsettled,
        ),
    ]
}

#[rstest]
fn each_status_row_has_an_example_that_the_function_answers() {
    let rows = status_rows();
    let examples = status_examples();

    for row in &rows {
        assert_eq!(
            examples
                .iter()
                .filter(|example| example.0 == row.name)
                .count(),
            1,
            "{}: examples",
            row.name
        );
    }

    for (name, kind, why_held, filled, last, pending, expected) in examples {
        let input = OrderStatus {
            status: kind,
            why_held: why_held.to_string(),
            filled,
            remaining: 0.0,
            ..Default::default()
        };
        assert_eq!(
            status_meaning_of(&input, last.as_ref(), pending),
            Some(expected),
            "{name}"
        );
    }
}

#[rstest]
fn a_filled_status_with_a_quantity_remaining_is_filled() {
    let input = OrderStatus {
        status: OrderStatusKind::Filled,
        filled: 911.41,
        remaining: 182.41,
        ..Default::default()
    };

    assert_eq!(
        status_meaning_of(&input, Some(&OrderStatusKind::PendingCancel), None),
        Some(OrderMeaning::Filled)
    );
}

#[rstest]
fn status_rows_cite_evidence() {
    for row in status_rows() {
        spec_evidence::check(MEANINGS, row.name, row.evidence);
    }
}

fn why_cell(why: &[Why]) -> String {
    if why == ANY_WHY {
        return "any".to_string();
    }
    why.iter()
        .map(|why| match why {
            Why::Empty => "empty",
            Why::Trigger => "`trigger`",
            Why::Locate => "`locate`",
            Why::Child => "`child`",
            Why::Other => "another text",
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn list_why_cell(row: &ListRow) -> String {
    if row.last.contains(&Last::None) && row.last_why == EMPTY {
        "empty, or no last status".to_string()
    } else {
        why_cell(row.last_why)
    }
}

fn fill_cell(fill: &[Fill]) -> String {
    if fill == ANY_FILL {
        return "any".to_string();
    }
    fill.iter()
        .map(|fill| match fill {
            Fill::Zero => "nothing",
            Fill::Some => "something",
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[rstest]
fn meanings_file_mirrors_the_status_table() {
    let mut table = String::from(
        "| Row | Status | `why_held` | Filled | Last status | Pending | Meaning | Evidence |\n| --- | --- | --- | --- | --- | --- | --- | --- |\n",
    );

    for row in status_rows() {
        let kinds = if row.kinds == KINDS {
            "any".to_string()
        } else {
            row.kinds
                .iter()
                .map(|kind| format!("`{kind:?}`"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        table += &format!(
            "| {} | {kinds} | {} | {} | {} | {} | `{:?}` | {} |\n",
            row.name,
            why_cell(row.why),
            fill_cell(row.fill),
            last_cell(row.last),
            pending_cell(row.pending),
            row.meaning,
            spec_evidence::cell(row.evidence)
        );
    }
    spec_evidence::assert_mirrored(MEANINGS, "order frames, statuses", &table);
}

/// Which listing a row is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Listing {
    Open,
    Completed,
}

const OPEN: &[Listing] = &[Listing::Open];
const COMPLETED: &[Listing] = &[Listing::Completed];
const ANY_LISTING: &[Listing] = &[Listing::Open, Listing::Completed];

/// The `completed_status` text of a completed row, in the classes the rows tell apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Comp {
    Trader,
    System,
    Rejected,
    Other,
}

const ANY_COMP: &[Comp] = &[Comp::Trader, Comp::System, Comp::Rejected, Comp::Other];

fn comp_class(text: &str) -> Comp {
    if text == "Cancelled by Trader" {
        Comp::Trader
    } else if text.starts_with("Cancelled by System:") {
        Comp::System
    } else if text.starts_with("Rejected by System:") {
        Comp::Rejected
    } else {
        Comp::Other
    }
}

/// Every `completed_status` text the tests send: the recorded ones, and near misses.
const COMPLETED_TEXTS: [&str; 9] = [
    "",
    "Cancelled by Trader",
    "cancelled by trader",
    "Cancelled by Trader: Fractional",
    "Rejected by System:",
    "Rejected by System: Order rejected - reason:The crypto buy order must be Minutes or IOC",
    "rejected by system:",
    "Cancelled by System: Partial Decimal Quantity",
    "cancelled by system:",
];

struct ListRow {
    name: &'static str,
    listing: &'static [Listing],
    kinds: &'static [Kind],
    comp: &'static [Comp],
    fill: &'static [Fill],
    last: &'static [Last],
    last_why: &'static [Why],
    pending: &'static [Pend],
    meaning: OrderMeaning,
    evidence: &'static [&'static str],
}

#[allow(clippy::too_many_arguments)]
fn list_row(
    name: &'static str,
    listing: &'static [Listing],
    kinds: &'static [Kind],
    fill: &'static [Fill],
    context: (&'static [Last], &'static [Why], &'static [Pend]),
    meaning: OrderMeaning,
    evidence: &'static [&'static str],
) -> ListRow {
    ListRow {
        name,
        listing,
        kinds,
        comp: ANY_COMP,
        fill,
        last: context.0,
        last_why: context.1,
        pending: context.2,
        meaning,
        evidence,
    }
}

const LIST_FALLBACK: &str = "another open row";
const COMPLETED_FALLBACK: &str = "completed: another row";

fn is_list_fallback(name: &str) -> bool {
    name == LIST_FALLBACK || name == COMPLETED_FALLBACK
}

fn list_rows() -> Vec<ListRow> {
    use Kind::*;
    const NONE_OR_WORKING: &[Last] = &[Last::None, Last::Working];
    const INACTIVE: &[Last] = &[Last::Inactive];
    const LOCATE: &[Why] = &[Why::Locate];
    const TRIGGER: &[Why] = &[Why::Trigger];
    const ANY_CONTEXT: (&[Last], &[Why], &[Pend]) = (ANY_LAST, ANY_WHY, ANY_PEND);
    let mut rows = vec![
        list_row(
            "open: PendingSubmit",
            OPEN,
            &[PendingSubmit],
            ZERO,
            (NO_STATUS, EMPTY, PLACE),
            working(Some(Hold::Unacknowledged)),
            &[OPTION_ACK],
        ),
        list_row(
            "open: working, not held",
            OPEN,
            &[PreSubmitted, Submitted],
            ZERO,
            (WORKING, EMPTY, NO_REQUEST),
            working(None),
            &[OPEN_EXCLUDES],
        ),
        list_row(
            "open: working, not held, change pending",
            OPEN,
            &[PreSubmitted, Submitted],
            ZERO,
            (WORKING, EMPTY, MODIFY),
            working(None),
            &[ACCEPTED_MODIFY],
        ),
        list_row(
            "open: PreSubmitted, trigger",
            OPEN,
            &[PreSubmitted],
            ZERO,
            (WORKING, TRIGGER, NO_REQUEST),
            working(Some(Hold::Trigger)),
            &[REFUSED_MODIFIES, WHY_HELD],
        ),
        list_row(
            "open: PreSubmitted, trigger, change pending",
            OPEN,
            &[PreSubmitted],
            ZERO,
            (WORKING, TRIGGER, MODIFY),
            working(Some(Hold::Trigger)),
            &[ASSUMED_MODIFY_ACCEPTED],
        ),
        list_row(
            "open: PendingCancel",
            OPEN,
            &[PendingCancel],
            ZERO,
            (NONE_OR_WORKING, EMPTY, CANCEL),
            OrderMeaning::CancelInFlight,
            &[WEEKEND_CANCEL, NON_US],
        ),
        list_row(
            "open: PendingCancel, change pending",
            OPEN,
            &[PendingCancel],
            ZERO,
            (NONE_OR_WORKING, EMPTY, MODIFY),
            OrderMeaning::CancelInFlight,
            &[ASSUMED_MODIFY_ACCEPTED],
        ),
        list_row(
            "open: Inactive (the recording may show pushed frames)",
            OPEN,
            &[Inactive],
            ZERO,
            (INACTIVE, EMPTY, NO_REQUEST),
            OrderMeaning::Inactive,
            &[REJECTED_201],
        ),
        list_row(
            "open: Inactive, locate",
            OPEN,
            &[Inactive],
            ZERO,
            (INACTIVE, LOCATE, ANY_PEND),
            working(Some(Hold::Locate)),
            &[ASSUMED_LOCATE],
        ),
        list_row(
            "completed: Filled",
            COMPLETED,
            &[Filled],
            &[Fill::Some],
            ANY_CONTEXT,
            OrderMeaning::Filled,
            &[COMPLETED_TOTAL],
        ),
        list_row(
            "completed: cancelled by the trader or the system",
            COMPLETED,
            &[Cancelled],
            ANY_FILL,
            ANY_CONTEXT,
            cancelled(false),
            &[COMPLETED_IDS, DELTA_NEUTRAL],
        ),
        list_row(
            "completed: rejected by the system",
            COMPLETED,
            &[Cancelled],
            ZERO,
            ANY_CONTEXT,
            rejected(true),
            &[CRYPTO, REJECTED_201],
        ),
        list_row(
            COMPLETED_FALLBACK,
            COMPLETED,
            &KINDS,
            ANY_FILL,
            ANY_CONTEXT,
            OrderMeaning::Finished,
            &["LIBRARY: a completed row is final; no row of the table reads how this one ended"],
        ),
        list_row(
            "open: a status ibapi does not model",
            OPEN,
            &[Unknown],
            ANY_FILL,
            ANY_CONTEXT,
            OrderMeaning::Unmodeled,
            &["LIBRARY: a status string this version of ibapi does not model"],
        ),
        list_row(
            LIST_FALLBACK,
            OPEN,
            &KINDS,
            ANY_FILL,
            ANY_CONTEXT,
            OrderMeaning::Unsettled,
            &[LIBRARY_NOT_RECORDED],
        ),
    ];

    for row in &mut rows {
        row.comp = match row.name {
            "completed: cancelled by the trader or the system" => &[Comp::Trader, Comp::System],
            "completed: rejected by the system" => &[Comp::Rejected],
            _ => ANY_COMP,
        };
    }
    rows
}

fn listed_input(kind: Kind, fill: Fill, completed: bool, text: &str) -> OrderData {
    OrderData {
        order: Order {
            filled_quantity: fill_amount(fill),
            ..Default::default()
        },
        order_state: OrderState {
            status: status_kind(kind),
            completed_status: if completed {
                text.to_string()
            } else {
                String::new()
            },
            ..Default::default()
        },
        ..Default::default()
    }
}

impl ListRow {
    #[allow(clippy::too_many_arguments)]
    fn covers(
        &self,
        listing: Listing,
        kind: Kind,
        comp: Comp,
        fill: Fill,
        last: Last,
        why: Why,
        pending: Pend,
    ) -> bool {
        self.listing.contains(&listing)
            && self.kinds.contains(&kind)
            && (listing == Listing::Open || self.comp.contains(&comp))
            && self.fill.contains(&fill)
            && self.last.contains(&last)
            && self.last_why.contains(&why)
            && self.pending.contains(&pending)
    }
}

/// The last statuses a list reader can hold, with the `why_held` of each: none, or every kind
/// with each class of `why_held`.
fn listed_contexts() -> Vec<(Option<OrderStatusKind>, Why)> {
    let mut contexts = vec![(None, Why::Empty)];

    for last in last_statuses().into_iter().flatten() {
        for (why, _) in WHY_INPUTS.iter().take(5) {
            contexts.push((Some(last.clone()), *why));
        }
    }
    contexts
}

#[rstest]
fn every_listed_row_and_context_meets_exactly_one_row() {
    let rows = list_rows();
    let mut combinations = 0;

    for listing in [Listing::Open, Listing::Completed] {
        for kind in KINDS {
            for fill in ANY_FILL {
                let texts: &[&str] = if listing == Listing::Open {
                    &[""]
                } else {
                    &COMPLETED_TEXTS
                };

                for text in texts {
                    for (last, last_why) in listed_contexts() {
                        for pending in pending_requests() {
                            let specific: Vec<_> = rows
                                .iter()
                                .filter(|row| {
                                    !is_list_fallback(row.name)
                                        && row.covers(
                                            listing,
                                            kind,
                                            comp_class(text),
                                            *fill,
                                            last_class(last.as_ref()),
                                            last_why,
                                            pend_class(pending),
                                        )
                                })
                                .collect();
                            let covering: Vec<_> = if specific.is_empty() {
                                rows.iter()
                                    .filter(|row| {
                                        is_list_fallback(row.name) && row.listing.contains(&listing)
                                    })
                                    .collect()
                            } else {
                                specific
                            };
                            let case = format!(
                                "{listing:?} {kind:?} {fill:?} {text:?}, last {last:?} ({last_why:?}), pending {pending:?}"
                            );
                            assert_eq!(
                                covering.len(),
                                1,
                                "{case}: rows {:?}",
                                covering.iter().map(|row| row.name).collect::<Vec<_>>()
                            );
                            let data =
                                listed_input(kind, *fill, listing == Listing::Completed, text);
                            let last_status = last.as_ref().map(|kind| OrderStatus {
                                status: kind.clone(),
                                why_held: why_text(last_why).to_string(),
                                ..Default::default()
                            });
                            let context = OrderContext {
                                last_status: last_status.as_ref(),
                                pending,
                            };
                            let meaning = order_meaning(
                                listed_frame(&data, listing == Listing::Completed),
                                &context,
                            );
                            assert_eq!(
                                meaning,
                                Some(covering[0].meaning.clone()),
                                "{case}: row {:?}",
                                covering[0].name
                            );
                            combinations += 1;
                        }
                    }
                }
            }
        }
    }
    assert_eq!(
        combinations,
        10 * 2 * (1 + COMPLETED_TEXTS.len()) * (1 + 10 * 5) * 4
    );
}

/// A hand-written case for each listing row: the listing, the status, `filled`, the
/// `completed_status`, the last status with its `why_held`, the pending request, and the meaning.
type ListExample = (
    &'static str,
    bool,
    OrderStatusKind,
    f64,
    &'static str,
    Option<(OrderStatusKind, &'static str)>,
    Option<OrderRequest>,
    OrderMeaning,
);

fn list_examples() -> Vec<ListExample> {
    use OrderRequest::{Cancel, Modify, Place};
    use OrderStatusKind::{
        Cancelled, Filled, Inactive, PendingCancel, PendingSubmit, PreSubmitted, Submitted,
    };
    vec![
        (
            "open: PendingSubmit",
            false,
            PendingSubmit,
            0.0,
            "",
            None,
            Some(Place),
            working(Some(Hold::Unacknowledged)),
        ),
        (
            "open: working, not held",
            false,
            Submitted,
            0.0,
            "",
            Some((Submitted, "")),
            None,
            working(None),
        ),
        (
            "open: working, not held, change pending",
            false,
            Submitted,
            0.0,
            "",
            Some((Submitted, "")),
            Some(Modify),
            working(None),
        ),
        (
            "open: PreSubmitted, trigger",
            false,
            PreSubmitted,
            0.0,
            "",
            Some((PreSubmitted, "trigger")),
            None,
            working(Some(Hold::Trigger)),
        ),
        (
            "open: PreSubmitted, trigger, change pending",
            false,
            PreSubmitted,
            0.0,
            "",
            Some((PreSubmitted, "trigger")),
            Some(Modify),
            working(Some(Hold::Trigger)),
        ),
        (
            "open: PendingCancel",
            false,
            PendingCancel,
            0.0,
            "",
            Some((PreSubmitted, "")),
            Some(Cancel),
            OrderMeaning::CancelInFlight,
        ),
        (
            "open: PendingCancel, change pending",
            false,
            PendingCancel,
            0.0,
            "",
            Some((PreSubmitted, "")),
            Some(Modify),
            OrderMeaning::CancelInFlight,
        ),
        (
            "open: Inactive (the recording may show pushed frames)",
            false,
            Inactive,
            0.0,
            "",
            Some((Inactive, "")),
            None,
            OrderMeaning::Inactive,
        ),
        (
            "open: Inactive, locate",
            false,
            Inactive,
            0.0,
            "",
            Some((Inactive, "locate")),
            None,
            working(Some(Hold::Locate)),
        ),
        (
            "completed: Filled",
            true,
            Filled,
            1.0,
            "",
            Some((Submitted, "")),
            Some(Cancel),
            OrderMeaning::Filled,
        ),
        (
            "completed: cancelled by the trader or the system",
            true,
            Cancelled,
            0.0,
            "Cancelled by System: Partial Decimal Quantity",
            Some((Submitted, "")),
            Some(Modify),
            cancelled(false),
        ),
        (
            "completed: rejected by the system",
            true,
            Cancelled,
            0.0,
            "Rejected by System: Order rejected - reason:The crypto buy order must be Minutes or IOC",
            Some((Inactive, "")),
            None,
            rejected(true),
        ),
        (
            COMPLETED_FALLBACK,
            true,
            Cancelled,
            0.0,
            "",
            Some((Submitted, "")),
            Some(Cancel),
            OrderMeaning::Finished,
        ),
        (
            "open: a status ibapi does not model",
            false,
            OrderStatusKind::Unknown("Frozen".to_string()),
            0.0,
            "",
            None,
            None,
            OrderMeaning::Unmodeled,
        ),
        (
            LIST_FALLBACK,
            false,
            Filled,
            1.0,
            "",
            None,
            None,
            OrderMeaning::Unsettled,
        ),
    ]
}

#[rstest]
fn each_listing_row_has_an_example_that_the_function_answers() {
    let examples = list_examples();

    for row in list_rows() {
        assert_eq!(
            examples
                .iter()
                .filter(|example| example.0 == row.name)
                .count(),
            1,
            "{}: examples",
            row.name
        );
    }

    for (name, completed, kind, filled, text, last, pending, expected) in examples {
        let data = OrderData {
            order: Order {
                filled_quantity: filled,
                ..Default::default()
            },
            order_state: OrderState {
                status: kind,
                completed_status: text.to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        let last_status = last.map(|(kind, why)| OrderStatus {
            status: kind,
            why_held: why.to_string(),
            ..Default::default()
        });
        let context = OrderContext {
            last_status: last_status.as_ref(),
            pending,
        };

        let meaning = order_meaning(listed_frame(&data, completed), &context);

        assert_eq!(meaning, Some(expected), "{name}");
    }
}

#[rstest]
fn listing_rows_cite_evidence() {
    for row in list_rows() {
        spec_evidence::check(MEANINGS, row.name, row.evidence);
    }
}

#[rstest]
fn meanings_file_mirrors_the_listing_table() {
    let mut table = String::from(
        "| Row | Listing | Status | `completed_status` | Filled | Last status | Its `why_held` | Pending | Meaning | Evidence |\n| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n",
    );

    for row in list_rows() {
        let listing = if row.listing == ANY_LISTING {
            "any"
        } else if row.listing == OPEN {
            "open"
        } else {
            "completed"
        };
        let kinds = if row.kinds == KINDS {
            "any".to_string()
        } else {
            row.kinds
                .iter()
                .map(|kind| format!("`{kind:?}`"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let comp = if row.listing == OPEN {
            "n/a".to_string()
        } else if row.comp == ANY_COMP {
            "any".to_string()
        } else {
            row.comp
                .iter()
                .map(|comp| match comp {
                    Comp::Trader => "`Cancelled by Trader`",
                    Comp::System => "starts `Cancelled by System:`",
                    Comp::Rejected => "starts `Rejected by System:`",
                    Comp::Other => "another text",
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        table += &format!(
            "| {} | {listing} | {kinds} | {comp} | {} | {} | {} | {} | `{:?}` | {} |\n",
            row.name,
            fill_cell(row.fill),
            last_cell(row.last),
            list_why_cell(&row),
            pending_cell(row.pending),
            row.meaning,
            spec_evidence::cell(row.evidence)
        );
    }
    spec_evidence::assert_mirrored(MEANINGS, "order frames, listings", &table);
}

/// A caller that keeps `OrderContext` by the rules on `OrderContext::pending`, and the frames
/// it sees for one order. It has one pending slot, and a request it sends replaces the open one.
struct Caller {
    last: Option<OrderStatus>,
    pending: Option<OrderRequest>,
    /// A `Filled` status arrived, and no notice has followed it yet.
    after_filled: bool,
}

enum Seen {
    Status(OrderStatusKind, &'static str, f64),
    Notice(i32, &'static str),
    Send(OrderRequest),
    Open(OrderStatusKind, f64, &'static str),
    Completed(OrderStatusKind, f64, &'static str),
}

impl Caller {
    fn new() -> Self {
        Self {
            last: None,
            pending: None,
            after_filled: false,
        }
    }

    /// Apply `seen`, and return what `order_meaning` says for it in the context before it.
    fn see(&mut self, seen: Seen) -> Option<OrderMeaning> {
        let context = OrderContext {
            last_status: self.last.as_ref(),
            pending: self.pending,
        };

        match seen {
            Seen::Send(request) => {
                self.pending = Some(request);
                None
            }
            Seen::Status(kind, why_held, filled) => {
                let status = OrderStatus {
                    status: kind.clone(),
                    why_held: why_held.to_string(),
                    filled,
                    ..Default::default()
                };
                let meaning = order_meaning(OrderFrame::Status(&status), &context);

                match (self.pending, &kind) {
                    (Some(OrderRequest::Place), _) => self.pending = None,
                    (
                        Some(OrderRequest::Modify),
                        OrderStatusKind::Cancelled
                        | OrderStatusKind::ApiCancelled
                        | OrderStatusKind::Inactive,
                    ) => self.pending = None,
                    (
                        Some(OrderRequest::Cancel),
                        OrderStatusKind::Filled
                        | OrderStatusKind::Cancelled
                        | OrderStatusKind::ApiCancelled,
                    ) => self.pending = None,
                    _ => {}
                }

                if kind == OrderStatusKind::Filled {
                    self.after_filled = true;
                }
                self.last = Some(status);
                meaning
            }
            Seen::Notice(code, text) => {
                let notice = test_notice(code, text);
                let meaning = order_meaning(OrderFrame::Notice(&notice), &context);
                match (self.pending, &meaning) {
                    (Some(OrderRequest::Place), _) => self.pending = None,
                    (Some(OrderRequest::Modify), Some(OrderMeaning::ModifyRefused { .. })) => {
                        self.pending = None;
                    }
                    (Some(OrderRequest::Modify), _) if self.after_filled => self.pending = None,
                    (Some(OrderRequest::Cancel), Some(OrderMeaning::CancelRefused(_))) => {
                        self.pending = None;
                    }
                    _ => {}
                }
                self.after_filled = false;
                meaning
            }
            Seen::Open(kind, filled, text) => self.listed(kind, filled, text, false, &context),
            Seen::Completed(kind, filled, text) => self.listed(kind, filled, text, true, &context),
        }
    }

    fn listed(
        &self,
        kind: OrderStatusKind,
        filled: f64,
        text: &str,
        completed: bool,
        context: &OrderContext<'_>,
    ) -> Option<OrderMeaning> {
        let data = OrderData {
            order: Order {
                filled_quantity: filled,
                ..Default::default()
            },
            order_state: OrderState {
                status: kind,
                completed_status: text.to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        order_meaning(listed_frame(&data, completed), context)
    }
}

fn walk(steps: Vec<(Seen, Option<OrderMeaning>)>) {
    let mut caller = Caller::new();
    for (index, (seen, expected)) in steps.into_iter().enumerate() {
        assert_eq!(caller.see(seen), expected, "step {index}");
    }
}

#[rstest]
fn a_plain_fill_is_working_then_filled() {
    use OrderStatusKind::{Filled, PreSubmitted, Submitted};
    walk(vec![
        (Seen::Send(OrderRequest::Place), None),
        (Seen::Status(PreSubmitted, "", 0.0), Some(working(None))),
        (Seen::Status(Submitted, "", 0.0), Some(working(None))),
        (Seen::Status(Filled, "", 100.0), Some(OrderMeaning::Filled)),
    ]);
}

#[rstest]
fn a_rejection_is_inactive_then_rejected_in_both_recorded_sequences() {
    use OrderStatusKind::{Inactive, PreSubmitted};
    walk(vec![
        (Seen::Send(OrderRequest::Place), None),
        (
            Seen::Status(Inactive, "", 0.0),
            Some(OrderMeaning::Inactive),
        ),
        (Seen::Notice(201, TEXT_201_TOO_LARGE), Some(rejected(true))),
    ]);
    walk(vec![
        (Seen::Send(OrderRequest::Place), None),
        (Seen::Status(PreSubmitted, "", 0.0), Some(working(None))),
        (
            Seen::Status(Inactive, "", 0.0),
            Some(OrderMeaning::Inactive),
        ),
        (Seen::Notice(201, TEXT_201_TOO_LARGE), Some(rejected(true))),
    ]);
}

/// The recordings show the 201 after the `Inactive` status; an `Inactive` status after the 201 is an
/// assumed order of arrival.
#[rstest]
fn an_assumed_201_before_the_inactive_status_rejects_and_the_status_is_inactive() {
    walk(vec![
        (Seen::Send(OrderRequest::Place), None),
        (Seen::Notice(201, TEXT_201_TOO_LARGE), Some(rejected(true))),
        (
            Seen::Status(OrderStatusKind::Inactive, "", 0.0),
            Some(OrderMeaning::Inactive),
        ),
    ]);
}

#[rstest]
fn an_exercise_is_advised_then_inactive_then_rejected() {
    walk(vec![
        (Seen::Send(OrderRequest::Place), None),
        (
            Seen::Notice(10349, TEXT_10349),
            Some(OrderMeaning::Advisory),
        ),
        (
            Seen::Status(OrderStatusKind::Inactive, "", 0.0),
            Some(OrderMeaning::Inactive),
        ),
        (Seen::Notice(201, TEXT_201_TOO_LARGE), Some(rejected(true))),
    ]);
}

#[rstest]
fn a_new_order_refused_with_200_is_rejected_and_its_cancel_is_not_found() {
    walk(vec![
        (Seen::Send(OrderRequest::Place), None),
        (Seen::Notice(200, TEXT_200), Some(rejected(false))),
        (Seen::Send(OrderRequest::Cancel), None),
        (
            Seen::Notice(10147, TEXT_10147),
            Some(refused(CancelReply::NotFound)),
        ),
    ]);
}

#[rstest]
fn a_new_order_during_an_outage_is_awaiting_creation_and_then_rejected() {
    walk(vec![
        (Seen::Send(OrderRequest::Place), None),
        (
            Seen::Notice(1104, TEXT_1104),
            Some(OrderMeaning::AwaitingCreation),
        ),
        (Seen::Notice(200, TEXT_200), Some(rejected(false))),
    ]);
}

#[rstest]
fn a_warning_then_the_first_status_is_working() {
    walk(vec![
        (Seen::Send(OrderRequest::Place), None),
        (
            Seen::Notice(399, TEXT_399_WARNING),
            Some(OrderMeaning::Advisory),
        ),
        (
            Seen::Status(OrderStatusKind::PreSubmitted, "", 0.0),
            Some(working(None)),
        ),
    ]);
}

#[rstest]
fn a_cancel_ends_with_the_status_and_its_202() {
    use OrderStatusKind::{Cancelled, PreSubmitted};
    walk(vec![
        (Seen::Send(OrderRequest::Place), None),
        (Seen::Status(PreSubmitted, "", 0.0), Some(working(None))),
        (Seen::Send(OrderRequest::Cancel), None),
        (Seen::Status(Cancelled, "", 0.0), Some(cancelled(false))),
        (Seen::Notice(202, TEXT_202_EMPTY), Some(cancelled(false))),
    ]);
}

#[rstest]
fn a_held_order_is_discarded_by_a_cancel() {
    walk(vec![
        (Seen::Send(OrderRequest::Cancel), None),
        (
            Seen::Status(OrderStatusKind::Cancelled, "", 0.0),
            Some(OrderMeaning::Unsettled),
        ),
        (Seen::Notice(202, TEXT_202_DISCARDED), Some(cancelled(true))),
        (Seen::Notice(161, TEXT_161), Some(cancelled(true))),
    ]);
}

#[rstest]
fn a_change_refused_after_its_echo_is_refused() {
    use OrderStatusKind::Submitted;
    walk(vec![
        (Seen::Send(OrderRequest::Place), None),
        (Seen::Status(Submitted, "", 0.0), Some(working(None))),
        (Seen::Send(OrderRequest::Modify), None),
        (Seen::Status(Submitted, "", 0.0), Some(working(None))),
        (
            Seen::Notice(201, TEXT_201_INVALID_PRICE),
            Some(modify_refused(false)),
        ),
    ]);
}

#[rstest]
fn a_change_overtaken_by_fills_is_refused_after_filled() {
    use OrderStatusKind::{Filled, PendingSubmit, Submitted};
    walk(vec![
        (Seen::Send(OrderRequest::Place), None),
        (Seen::Status(Submitted, "", 0.0), Some(working(None))),
        (Seen::Send(OrderRequest::Modify), None),
        (
            Seen::Status(PendingSubmit, "", 100.0),
            Some(working(Some(Hold::Unacknowledged))),
        ),
        (Seen::Status(Filled, "", 200.0), Some(OrderMeaning::Filled)),
        (
            Seen::Notice(201, TEXT_201_FILLED),
            Some(modify_refused(true)),
        ),
    ]);
}

#[rstest]
fn a_change_then_a_cancel_replaces_the_change() {
    use OrderStatusKind::{Cancelled, Submitted};
    walk(vec![
        (Seen::Send(OrderRequest::Place), None),
        (Seen::Status(Submitted, "", 0.0), Some(working(None))),
        (Seen::Send(OrderRequest::Modify), None),
        (Seen::Send(OrderRequest::Cancel), None),
        (Seen::Status(Cancelled, "", 0.0), Some(cancelled(false))),
        (Seen::Notice(202, TEXT_202_EMPTY), Some(cancelled(false))),
    ]);
    walk(vec![
        (Seen::Send(OrderRequest::Place), None),
        (Seen::Status(Submitted, "", 0.0), Some(working(None))),
        (Seen::Send(OrderRequest::Modify), None),
        (Seen::Send(OrderRequest::Cancel), None),
        (
            Seen::Notice(201, TEXT_201_INVALID_PRICE),
            Some(OrderMeaning::Unsettled),
        ),
    ]);
}

#[rstest]
fn an_accepted_change_leaves_a_later_fill_and_the_first_notice_after_it_ends_the_change() {
    use OrderStatusKind::{Filled, Submitted};
    walk(vec![
        (Seen::Send(OrderRequest::Place), None),
        (Seen::Status(Submitted, "", 0.0), Some(working(None))),
        (Seen::Send(OrderRequest::Modify), None),
        (Seen::Status(Submitted, "", 0.0), Some(working(None))),
        (Seen::Status(Submitted, "", 50.0), Some(working(None))),
        (Seen::Status(Filled, "", 100.0), Some(OrderMeaning::Filled)),
        (
            Seen::Notice(399, TEXT_399_CASH),
            Some(OrderMeaning::Unsettled),
        ),
        (
            Seen::Notice(201, TEXT_201_FILLED),
            Some(OrderMeaning::Unsettled),
        ),
    ]);
}

#[rstest]
fn a_reconnecting_caller_reads_an_open_row_and_then_its_status() {
    use OrderStatusKind::{PreSubmitted, Submitted};
    walk(vec![
        (
            Seen::Open(Submitted, 0.0, ""),
            Some(OrderMeaning::Unsettled),
        ),
        (Seen::Status(Submitted, "", 0.0), Some(working(None))),
        (Seen::Open(Submitted, 0.0, ""), Some(working(None))),
    ]);
    walk(vec![
        (
            Seen::Open(PreSubmitted, 0.0, ""),
            Some(OrderMeaning::Unsettled),
        ),
        (
            Seen::Status(PreSubmitted, "trigger", 0.0),
            Some(working(Some(Hold::Trigger))),
        ),
        (
            Seen::Open(PreSubmitted, 0.0, ""),
            Some(working(Some(Hold::Trigger))),
        ),
    ]);
}

#[rstest]
fn a_reconnecting_caller_reads_a_completed_row_whatever_it_remembers() {
    use OrderStatusKind::{Cancelled, Submitted};
    let mut caller = Caller::new();
    caller.last = Some(status(&Submitted));
    caller.pending = Some(OrderRequest::Cancel);

    assert_eq!(
        caller.see(Seen::Completed(Cancelled, 0.0, "Cancelled by Trader")),
        Some(cancelled(false))
    );

    caller.pending = Some(OrderRequest::Modify);
    assert_eq!(
        caller.see(Seen::Completed(Cancelled, 0.0, "")),
        Some(OrderMeaning::Finished)
    );
}
