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

//! What an order frame means for the order, given what the caller knows of it. The rows are in
//! `order_meaning/MEANINGS.md`, each with its evidence.

use ibapi::{
    notices::{CancelReply, Notice, NoticeCategory, ORDER_CREATION_PENDING_CODE},
    orders::{OrderData, OrderStatus, OrderStatusKind},
};

use super::spec_gap::warn_spec_gap;

/// One frame TWS sent about an order, for [`order_meaning`].
#[derive(Clone, Copy, Debug)]
pub(super) enum OrderFrame<'a> {
    /// A notice about the order: an error, a warning, or a confirmation.
    Notice(&'a Notice),
    /// An `OrderStatus` frame for the order.
    Status(&'a OrderStatus),
    /// A row of an open-orders reply.
    ///
    /// A row carries no `why_held`. TWS follows each open row with the order's `OrderStatus`, in the
    /// same reply and when it lists the open orders at connect (`#overlapping-open-order-requests`
    /// and `#auto_open_orders-draws-no-reply` in `docs/wire-facts/orders.md`: a reply of
    /// `reqAllOpenOrders` drew an order, its status and an end marker, and at connect TWS sent the
    /// resting order, its status and an `OpenOrderEnd`), and that status carries the `why_held`. Pass the status as a
    /// [`Status`](Self::Status) frame too. An open row alone, with no status known for the order,
    /// says the order is listed and not whether it is held, and is `Unsettled`.
    ///
    /// A held order (`transmit` false) is in no list. The function cannot read an absence: what
    /// a missing order means depends on when the caller read the lists, and the caller decides.
    Open(&'a OrderData),
    /// A row of a completed-orders reply. A completed row is final and needs no context.
    ///
    /// The same absence rule as for an [open row](Self::Open) holds.
    Completed(&'a OrderData),
}

/// What the caller knows of an order when a frame about it arrives, for [`order_meaning`].
///
/// The same frame can mean different things for different orders. A 201 after an
/// [`Inactive`](OrderStatusKind::Inactive) status rejects the order. A 201 after a working status,
/// while a modify is pending, rejects only that change, and the order goes on working. The last
/// status TWS sent for the order and the request that is still open tell the two apart.
///
/// Both fields are the caller's to keep. A stale `last_status` gives a wrong meaning, and the
/// function cannot check it. A caller that keeps `pending` by the rules on the field is in the
/// contexts the table lists; any other context gets [`Unsettled`](OrderMeaning::Unsettled).
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct OrderContext<'a> {
    /// The last status TWS sent for the order before this frame, or `None` when TWS sent none.
    pub(super) last_status: Option<&'a OrderStatus>,
    /// The caller's own request for the order that is still open, or `None`. An order has one
    /// pending slot: a request the caller sends replaces an open one. A notice refuses a request
    /// when `order_meaning` answers it with [`ModifyRefused`](OrderMeaning::ModifyRefused) or
    /// [`CancelRefused`](OrderMeaning::CancelRefused). A request is open from the moment the
    /// caller sends it:
    ///
    /// - [`Place`](OrderRequest::Place): until the first status for the order, or the first
    ///   notice for it, arrives. Either one ends it, so a status that follows a notice finds
    ///   `None`.
    /// - [`Modify`](OrderRequest::Modify): until a notice refuses it, a `Cancelled`,
    ///   `ApiCancelled` or `Inactive` status arrives, the first notice after a `Filled` status
    ///   arrives, or the caller sends another request. An accepted modify draws no positive
    ///   answer, and a status that echoes it proves nothing: TWS refused modifies with a 201 after
    ///   echoing statuses, and after `Filled`. A caller may end `Modify` after a bounded wait of
    ///   its choosing. Ending it early is safe: a late refusal then reads
    ///   [`Unsettled`](OrderMeaning::Unsettled). Recorded refusals followed the first echoed
    ///   status by 0.0 to 5.7 ms (`docs/wire-facts/orders.md#refused-modifies-leave-the-order-working`).
    /// - [`Cancel`](OrderRequest::Cancel): until a `Filled`, `Cancelled` or `ApiCancelled` status
    ///   arrives, a notice refuses it, or the caller sends another request. A notice that follows
    ///   the terminal status, such as a 202 or a 161, finds `None`.
    pub(super) pending: Option<OrderRequest>,
}

/// A request the caller sent for an order, in [`OrderContext::pending`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OrderRequest {
    /// A new order sent with `place_order` under an order id TWS has not seen, or an exercise
    /// sent with `exercise_options`, which takes an order id too.
    Place,
    /// A change to an order, sent with `place_order` under the id of an existing order.
    Modify,
    /// A cancel, sent with `cancel_order`.
    Cancel,
}

/// What a frame says about an order, from [`order_meaning`].
///
/// The meaning is what the frame and its context establish, not what became of the order:
/// [`Unsettled`](Self::Unsettled) is the answer when they do not say, and the caller then reads
/// the order lists. `order_meaning/MEANINGS.md` lists every frame with the meaning it gets and the
/// recording that shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum OrderMeaning {
    /// TWS has the order but has not created it at IB. It is neither created nor refused.
    AwaitingCreation,
    /// The order works at IB, held or not.
    Working {
        /// Why TWS holds the order, or `None` when it is not held.
        hold: Option<Hold>,
    },
    /// A cancel is in flight, whether the caller asked for it or not. The order can still fill
    /// or go back to working.
    CancelInFlight,
    /// The order filled. A fill can leave a quantity in `remaining`: TWS cancels the rest of an
    /// order sized in cash.
    Filled,
    /// The order is cancelled.
    Cancelled {
        /// TWS's 202 reason says it discarded the order rather than cancel it at the exchange:
        /// a held order, or one TWS refused at entry (461, 10311). A 161 after a `Cancelled`
        /// status gives `true`: every recorded 161 after a `Cancelled` status followed a 202
        /// that named a discard, and a working order's cancel drew no 161.
        discarded: bool,
    },
    /// TWS refused the order.
    Rejected {
        /// TWS holds a record of the order, with a permanent id. When `false`, TWS created
        /// nothing, and a cancel of the id draws 10147.
        created: bool,
    },
    /// TWS refused a change to the order. The order is as it was.
    ModifyRefused {
        /// The order had already ended.
        finished: bool,
    },
    /// TWS refused a cancel, or could not settle it.
    CancelRefused(CancelReply),
    /// TWS goes on with the order and tells the caller something about it, in the contexts a
    /// row of the table shows. The order's state does not change.
    Advisory,
    /// IB reports the order inactive and has not said why. A 201 for the order makes it
    /// rejected ([`Rejected`](Self::Rejected)). A `why_held` of "locate" makes it working and
    /// held ([`Working`](Self::Working) with [`Hold::Locate`]). The caller waits for the notice
    /// and reads the order lists if none comes.
    Inactive,
    /// The frame is one the table knows, or a notice that proves nothing, and the context is
    /// not one where a recording shows what it means. Read the order lists. A caller that
    /// already holds a terminal meaning keeps it: an `Unsettled` frame, or an
    /// [`Inactive`](Self::Inactive) status that follows a 201, after `Filled`, `Cancelled`, or
    /// `Rejected` does not reopen the order.
    Unsettled,
    /// The order ended, and the row says no more: a completed-orders row whose status and text no
    /// row of the table reads. A completed row is final, so it is never `Unsettled`.
    Finished,
    /// An `OrderStatus` with a status string this version of ibapi does not model
    /// ([`OrderStatusKind::Unknown`]).
    Unmodeled,
}

/// Why TWS holds an order that works at IB, in [`OrderMeaning::Working`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Hold {
    /// IB has not yet acknowledged the order: TWS sent it on and has had no answer (status
    /// `PendingSubmit`).
    Unacknowledged,
    /// A simulated order waits for its trigger.
    Trigger,
    /// A short sale waits for shares to borrow.
    Locate,
    /// A child order waits for its parent (`why_held` "child").
    Child,
}

/// The codes TWS sends under request id 0 for a refused modify, so they name no order.
pub(super) const REQUEST_ID_ZERO_CODES: [i32; 3] = [355, 10242, 10318];

/// What `frame` means for an order, given what the caller knows of it, or `None` when the
/// frame concerns no order.
///
/// A frame's meaning often depends on context. The notice 201 rejects a new order and also
/// refuses a change to a working one, and a 161 follows a cancel that ended the order as well
/// as one that changed nothing. `context` supplies the last status and the pending request that
/// tell these apart. A row of the table gives a definite meaning only for the contexts where a
/// recording shows the frame; the answer for every other context is
/// [`Unsettled`](OrderMeaning::Unsettled).
///
/// - **`None`**: a notice of a category that never concerns an order (a warning, or a
///   connectivity, data farm, request, or data advisory notice) whose code the table does not
///   list. A status or a listed row always gets `Some`.
/// - **`Unsettled`**: a code or status the table lists, in a context no recording shows, or a
///   notice that proves nothing about an order, such as an unlisted code of the order-rejection
///   range. The caller reads the order lists. A completed row is never `Unsettled`.
/// - **`Advisory`**: TWS goes on with the order: a 399 with a `Warning:` line or a 10349 in the
///   contexts the table shows, and a 2109. It changes nothing about the order's state.
///
/// The function logs a `spec gap` warning, once per call, for the two rows that rest on no
/// recording and cannot be forced (a 201 for a working order with nothing pending, and a 135),
/// and for a notice category or cancel reply that a later ibapi adds, which reads as `Unsettled`.
/// A caller that passes one frame to this function sees one line per such frame, not one per
/// frame it holds for the order.
///
/// The rows are in [`order_meaning/MEANINGS.md`](order_meaning/MEANINGS.md),
/// each with the recording that shows it, or a note that none does yet.
///
/// Pass a 1104 only for an order it names ([`Notice::pending_order_ids`]); the notice carries
/// the ids in its text and nowhere else. The [`REQUEST_ID_ZERO_CODES`] arrive under request id 0
/// and name no order: pass one to an order only when the caller has exactly one request pending
/// across all its orders and that request is a [`Modify`](OrderRequest::Modify). Otherwise the
/// notice cannot be attributed to an order, and the caller reads the order lists.
pub(super) fn order_meaning(
    frame: OrderFrame<'_>,
    context: &OrderContext<'_>,
) -> Option<OrderMeaning> {
    match frame {
        OrderFrame::Notice(notice) => notice_meaning(notice, context),
        OrderFrame::Status(status) => Some(status_meaning(status, context)),
        OrderFrame::Open(order) => Some(open_meaning(order, context)),
        OrderFrame::Completed(order) => Some(completed_meaning(order)),
    }
}

fn when(condition: bool, meaning: OrderMeaning) -> OrderMeaning {
    if condition {
        meaning
    } else {
        OrderMeaning::Unsettled
    }
}

pub(super) fn is_working(status: Option<&OrderStatusKind>) -> bool {
    matches!(
        status,
        Some(
            OrderStatusKind::PendingSubmit
                | OrderStatusKind::PreSubmitted
                | OrderStatusKind::Submitted
        )
    )
}

/// Whether `notice` refuses a modify that a pending cancel hides from [`order_meaning`], because
/// a cancel the caller sent replaced the modify in the slot or the modify went out behind the
/// cancel. The recordings show TWS refusing the modify of a working order with a 201 or a 388, as
/// it would without the cancel, and with a 104 when the cancel went out first. The cancel's own
/// answer then settles it: `Cancelled`, or `Filled` and a refusal of the cancel. A last status
/// that is not working, such as `PendingCancel`, gives `false`, and the caller reads the order
/// lists. The caller must also hold a modify pending.
pub(super) fn refuses_modify_under_cancel(notice: &Notice, context: &OrderContext<'_>) -> bool {
    context.pending == Some(OrderRequest::Cancel)
        && is_working(context.last_status.map(|status| &status.status))
        && matches!(notice.code, 104 | 201 | 388)
}

/// Whether `notice` refuses a new order: a 439, or a notice that rejects an order while its
/// placement is pending. It reads the code alone, for a caller whose context no longer shows the
/// request, as after another notice ended it.
pub(super) fn refuses_new_order(notice: &Notice) -> bool {
    let placing = OrderContext {
        last_status: None,
        pending: Some(OrderRequest::Place),
    };

    notice.code == 439
        || matches!(
            notice_meaning(notice, &placing),
            Some(OrderMeaning::Rejected { .. })
        )
}

fn notice_meaning(notice: &Notice, context: &OrderContext<'_>) -> Option<OrderMeaning> {
    let last = context.last_status.map(|status| &status.status);
    let pending = context.pending;
    let working = is_working(last);
    let first_place = last.is_none() && pending == Some(OrderRequest::Place);
    let modifying = pending == Some(OrderRequest::Modify);

    if let Some(reply) = notice.cancel_reply() {
        return Some(cancel_meaning(notice, reply, last, pending));
    }

    let meaning = match notice.code {
        ORDER_CREATION_PENDING_CODE => when(
            (last.is_none() && (pending == Some(OrderRequest::Place) || pending.is_none()))
                || (last == Some(&OrderStatusKind::ApiPending) && pending.is_none()),
            OrderMeaning::AwaitingCreation,
        ),
        200 => when(
            last.is_none() && (pending == Some(OrderRequest::Place) || pending.is_none()),
            OrderMeaning::Rejected { created: false },
        ),
        388 if modifying && working => OrderMeaning::ModifyRefused { finished: false },
        110 | 388 | 10243 | 10244 | 10317 => {
            when(first_place, OrderMeaning::Rejected { created: false })
        }
        code if REQUEST_ID_ZERO_CODES.contains(&code) => match (modifying && working, code) {
            (true, _) => OrderMeaning::ModifyRefused { finished: false },
            (false, 10318) => when(first_place, OrderMeaning::Rejected { created: false }),
            (false, _) => OrderMeaning::Unsettled,
        },
        103 => match (last, pending) {
            (None, Some(OrderRequest::Place)) => OrderMeaning::Rejected { created: false },
            (None, Some(OrderRequest::Modify)) => OrderMeaning::ModifyRefused { finished: false },
            _ => OrderMeaning::Unsettled,
        },
        461 | 10311 => when(first_place, OrderMeaning::Rejected { created: true }),
        201 => match (last, pending) {
            (Some(OrderStatusKind::Inactive), None) | (None, Some(OrderRequest::Place)) => {
                OrderMeaning::Rejected { created: true }
            }
            (Some(OrderStatusKind::Filled), Some(OrderRequest::Modify)) => {
                OrderMeaning::ModifyRefused { finished: true }
            }
            (_, Some(OrderRequest::Modify)) if working => {
                OrderMeaning::ModifyRefused { finished: false }
            }
            (_, None) if working => {
                warn_gap(notice, last, pending);
                OrderMeaning::Unsettled
            }
            _ => OrderMeaning::Unsettled,
        },
        321 => match (last, pending) {
            (None, Some(OrderRequest::Place)) => OrderMeaning::Rejected { created: false },
            (_, Some(OrderRequest::Modify)) if working => {
                OrderMeaning::ModifyRefused { finished: false }
            }
            _ => OrderMeaning::Unsettled,
        },
        104 => when(
            modifying
                && matches!(
                    last,
                    Some(
                        OrderStatusKind::Cancelled
                            | OrderStatusKind::Filled
                            | OrderStatusKind::Inactive
                    )
                ),
            OrderMeaning::ModifyRefused { finished: true },
        ),
        105 | 329 | 434 | 10067 | 10241 => when(
            modifying && working,
            OrderMeaning::ModifyRefused { finished: false },
        ),
        399 => when(first_place && notice.is_warning(), OrderMeaning::Advisory),
        10349 => when(first_place, OrderMeaning::Advisory),
        2109 => OrderMeaning::Advisory,
        404 => OrderMeaning::Working {
            hold: Some(Hold::Locate),
        },
        135 => {
            warn_gap(notice, last, pending);
            OrderMeaning::Unsettled
        }
        10363 => OrderMeaning::Unsettled,
        _ => {
            return match notice.category() {
                NoticeCategory::Cancellation
                | NoticeCategory::Warning
                | NoticeCategory::SystemMessage
                | NoticeCategory::DataAdvisory => None,
                NoticeCategory::OrderRejection
                | NoticeCategory::OrderChangeRejection
                | NoticeCategory::RequestError
                | NoticeCategory::Error => Some(OrderMeaning::Unsettled),
                _ => {
                    warn_gap(notice, last, pending);
                    Some(OrderMeaning::Unsettled)
                }
            };
        }
    };
    Some(meaning)
}

fn cancel_meaning(
    notice: &Notice,
    reply: CancelReply,
    last: Option<&OrderStatusKind>,
    pending: Option<OrderRequest>,
) -> OrderMeaning {
    let cancelling = pending == Some(OrderRequest::Cancel);
    let after_cancelled = last == Some(&OrderStatusKind::Cancelled) && pending.is_none();
    let states = |state: &str| notice.message.contains(&format!("state: {state}"));
    match &reply {
        CancelReply::Cancelled { discarded } => match notice
            .message
            .split_once("reason:")
            .map(|(_, reason)| reason.trim())
        {
            Some(_) if *discarded => {
                when(after_cancelled, OrderMeaning::Cancelled { discarded: true })
            }
            Some("") => when(
                after_cancelled,
                OrderMeaning::Cancelled { discarded: false },
            ),
            Some(_) | None => OrderMeaning::Unsettled,
        },
        CancelReply::NotFound => when(cancelling, OrderMeaning::CancelRefused(reply)),
        CancelReply::InState { state } => match state {
            Some(OrderStatusKind::PendingCancel) => when(
                cancelling
                    && states("PendingCancel")
                    && (is_working(last) || last == Some(&OrderStatusKind::PendingCancel)),
                OrderMeaning::CancelInFlight,
            ),
            Some(OrderStatusKind::Filled) => when(
                cancelling
                    && states("Filled")
                    && matches!(last, None | Some(OrderStatusKind::Filled)),
                OrderMeaning::CancelRefused(reply),
            ),
            Some(OrderStatusKind::Cancelled) => when(
                cancelling
                    && states("Cancelled")
                    && matches!(last, None | Some(OrderStatusKind::Cancelled)),
                OrderMeaning::CancelRefused(reply),
            ),
            Some(OrderStatusKind::Unknown(_)) | None => {
                when(cancelling, OrderMeaning::CancelRefused(reply))
            }
            Some(_) => OrderMeaning::Unsettled,
        },
        CancelReply::Inconclusive => {
            when(after_cancelled, OrderMeaning::Cancelled { discarded: true })
        }
        _ => {
            warn_gap(notice, last, pending);
            OrderMeaning::Unsettled
        }
    }
}

fn status_meaning(status: &OrderStatus, context: &OrderContext<'_>) -> OrderMeaning {
    let last = context.last_status.map(|status| &status.status);
    let pending = context.pending;
    let working = is_working(last);
    let held = status.why_held.as_str();
    let filled = status.filled > 0.0;
    let none = last.is_none();
    let pending_cancel = last == Some(&OrderStatusKind::PendingCancel);
    let place = pending == Some(OrderRequest::Place);
    let modify = pending == Some(OrderRequest::Modify);
    let cancel = pending == Some(OrderRequest::Cancel);
    let nothing = pending.is_none();

    match &status.status {
        OrderStatusKind::ApiPending => when(
            held.is_empty() && !filled && none && place,
            OrderMeaning::AwaitingCreation,
        ),
        OrderStatusKind::PendingSubmit => when(
            held.is_empty() && ((none && place && !filled) || (working && modify)),
            OrderMeaning::Working {
                hold: Some(Hold::Unacknowledged),
            },
        ),
        OrderStatusKind::PreSubmitted | OrderStatusKind::Submitted => match held {
            "" => when(
                (none && (place || nothing))
                    || (working && (nothing || modify))
                    || (last == Some(&OrderStatusKind::ApiPending) && nothing && !filled),
                OrderMeaning::Working { hold: None },
            ),
            "trigger" if status.status == OrderStatusKind::PreSubmitted => when(
                !filled && ((none && (place || nothing)) || (working && (nothing || modify))),
                OrderMeaning::Working {
                    hold: Some(Hold::Trigger),
                },
            ),
            "child" if status.status == OrderStatusKind::PreSubmitted => when(
                !filled && none && place,
                OrderMeaning::Working {
                    hold: Some(Hold::Child),
                },
            ),
            _ => OrderMeaning::Unsettled,
        },
        OrderStatusKind::PendingCancel => when(
            held.is_empty() && ((working && (cancel || nothing || modify)) || (none && cancel)),
            OrderMeaning::CancelInFlight,
        ),
        OrderStatusKind::Filled => when(
            held.is_empty()
                && filled
                && ((working && (nothing || modify || cancel))
                    || (pending_cancel && (nothing || cancel || modify))),
            OrderMeaning::Filled,
        ),
        OrderStatusKind::Cancelled => when(
            held.is_empty()
                && ((working && cancel) || (pending_cancel && (cancel || nothing || modify))),
            OrderMeaning::Cancelled { discarded: false },
        ),
        OrderStatusKind::ApiCancelled => when(
            held.is_empty() && !filled && none && cancel,
            OrderMeaning::Cancelled { discarded: false },
        ),
        OrderStatusKind::Inactive => match held {
            "" => when(
                !filled && ((none && (place || nothing)) || (working && nothing)),
                OrderMeaning::Inactive,
            ),
            "locate" => when(
                !filled && (matches!(last, None | Some(OrderStatusKind::ApiPending)) || working),
                OrderMeaning::Working {
                    hold: Some(Hold::Locate),
                },
            ),
            _ => OrderMeaning::Unsettled,
        },
        OrderStatusKind::Unknown(_) => OrderMeaning::Unmodeled,
    }
}

fn completed_meaning(data: &OrderData) -> OrderMeaning {
    let status = &data.order_state.status;
    let filled = data.order.filled_quantity > 0.0;
    let text = data.order_state.completed_status.as_str();

    match status {
        OrderStatusKind::Filled if filled => OrderMeaning::Filled,
        OrderStatusKind::Cancelled
            if text == "Cancelled by Trader" || text.starts_with("Cancelled by System:") =>
        {
            OrderMeaning::Cancelled { discarded: false }
        }
        OrderStatusKind::Cancelled if !filled && text.starts_with("Rejected by System:") => {
            OrderMeaning::Rejected { created: true }
        }
        _ => OrderMeaning::Finished,
    }
}

fn open_meaning(data: &OrderData, context: &OrderContext<'_>) -> OrderMeaning {
    let last = context.last_status.map(|status| &status.status);
    let last_held = context.last_status.map(|status| status.why_held.as_str());
    let pending = context.pending;
    let status = &data.order_state.status;
    let filled = data.order.filled_quantity > 0.0;
    let quiet = last_held.is_none_or(str::is_empty);

    if let OrderStatusKind::Unknown(_) = status {
        return OrderMeaning::Unmodeled;
    }

    if filled {
        return OrderMeaning::Unsettled;
    }
    let changing = matches!(pending, None | Some(OrderRequest::Modify));

    match status {
        OrderStatusKind::PendingSubmit => when(
            last.is_none() && pending == Some(OrderRequest::Place),
            OrderMeaning::Working {
                hold: Some(Hold::Unacknowledged),
            },
        ),
        OrderStatusKind::PreSubmitted | OrderStatusKind::Submitted
            if is_working(last) && changing =>
        {
            match last_held {
                Some("") => OrderMeaning::Working { hold: None },
                Some("trigger") if status == &OrderStatusKind::PreSubmitted => {
                    OrderMeaning::Working {
                        hold: Some(Hold::Trigger),
                    }
                }
                _ => OrderMeaning::Unsettled,
            }
        }
        OrderStatusKind::PendingCancel => when(
            quiet
                && (last.is_none() || is_working(last))
                && matches!(pending, Some(OrderRequest::Cancel | OrderRequest::Modify)),
            OrderMeaning::CancelInFlight,
        ),
        OrderStatusKind::Inactive if last == Some(&OrderStatusKind::Inactive) => match last_held {
            Some("") => when(pending.is_none(), OrderMeaning::Inactive),
            Some("locate") => OrderMeaning::Working {
                hold: Some(Hold::Locate),
            },
            _ => OrderMeaning::Unsettled,
        },
        _ => OrderMeaning::Unsettled,
    }
}

fn warn_gap(notice: &Notice, last: Option<&OrderStatusKind>, pending: Option<OrderRequest>) {
    let state = format!(
        "last status {}, pending {}",
        last.map_or("none", OrderStatusKind::as_str),
        pending.map_or("none".to_string(), |request| format!("{request:?}"))
    );
    warn_spec_gap("order frames", &state, notice);
}

#[cfg(test)]
mod tests;
