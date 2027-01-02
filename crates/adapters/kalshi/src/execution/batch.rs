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

use std::{
    collections::HashMap,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use anyhow::Context;
use nautilus_live::execution::failure::CommandFailure;
use nautilus_model::{enums::OrderStatus, orders::Order};
use nautilus_network::http::Method;
use rust_decimal::Decimal;

use super::{
    mutation::Mutation,
    stream::PrivateStreamCommand,
    submit::{self, Submission},
};
use crate::http::{
    error::KalshiHttpError,
    models::{
        BatchCancelOrder, BatchCancelResponse, BatchCreateOrder, BatchCreateResponse,
        CreateOrderResponse, Field,
    },
    query::{BatchCancelRequest, BatchCreateRequest, CancelOrderRequest},
};

const RECOVERY_POLL_INTERVAL: Duration = Duration::from_millis(20);

pub(super) struct SubmissionBatch {
    pub(super) submissions: Vec<Submission>,
}

impl SubmissionBatch {
    pub(super) async fn run(mut self) {
        let epoch = self.submissions[0].ws_client.connection_epoch();
        let cancellation = self.submissions[0].cancellation.clone();
        let prepared = tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(anyhow::anyhow!("Kalshi list canceled before dispatch")),
            result = self.prepare() => result,
        };

        let (holds, size) = match prepared {
            Ok(value) => value,
            Err(e) => {
                self.deny(&e.to_string());
                return;
            }
        };

        if let Err(e) = self.admit(holds) {
            self.deny(&e.to_string());
            return;
        }

        let mut blocked = false;
        for chunk in self.submissions.chunks(size) {
            if blocked {
                for child in chunk {
                    child.reject(submit::NOT_SENT_REASON, false);
                }

                continue;
            }

            blocked = !submit_orders(chunk, epoch).await;
        }
    }

    async fn prepare(&self) -> anyhow::Result<(Vec<Decimal>, usize)> {
        let size = self.submissions[0].http.batch_size(Method::POST).await?;
        let mut holds = Vec::with_capacity(self.submissions.len());
        for child in &self.submissions {
            holds.push(submit::prepare(
                &child.order,
                &child.definition,
                &child.request,
            )?);
        }

        Ok((holds, size))
    }

    fn admit(&mut self, holds: Vec<Decimal>) -> anyhow::Result<()> {
        let state = Arc::clone(&self.submissions[0].state);
        let mut state = state.lock().expect("private state lock is not poisoned");
        self.submissions
            .iter_mut()
            .zip(holds)
            .try_for_each(|(child, hold)| child.admit(&mut state, hold))
    }

    fn deny(&mut self, reason: &str) {
        for child in &mut self.submissions {
            if child.order.status() == OrderStatus::Initialized {
                child.deny(&format!("VALIDATION_FAILED: {reason}"));
            } else {
                child.reject(submit::NOT_SENT_REASON, false);
            }
        }
    }
}

pub(super) struct CancellationBatch {
    pub(super) mutations: Vec<Mutation>,
}

impl CancellationBatch {
    pub(super) async fn run(mut self) {
        let epoch = self.mutations[0].epoch;
        let cancellation = self.mutations[0].cancellation.clone();

        while !self.mutations.is_empty() {
            let prepared = tokio::select! {
                biased;
                () = cancellation.cancelled() => Err(anyhow::anyhow!("Kalshi batch cancel stopped before dispatch")),
                result = self.prepare(epoch) => result,
            };

            let size = match prepared {
                Ok(size) => size,
                Err(e) => {
                    for child in &self.mutations {
                        child.reject_validation(&e.to_string());
                    }

                    return;
                }
            };

            let (prepared, pending): (Vec<_>, Vec<_>) = std::mem::take(&mut self.mutations)
                .into_iter()
                .partition(|child| child.order.venue_order_id().is_some());
            self.mutations = pending;

            if !cancel_chunks(&prepared, size, epoch).await {
                reject_cancellations(&self.mutations);
                return;
            }
        }
    }

    async fn prepare(&mut self, epoch: (u64, u64)) -> anyhow::Result<usize> {
        let size = self.mutations[0].http.batch_size(Method::DELETE).await?;

        loop {
            let first = &self.mutations[0];
            let state = Arc::clone(&first.state);

            let (prepared, resolved) = {
                let mut state = state.lock().expect("private state lock is not poisoned");
                anyhow::ensure!(
                    first.ws_client.connection_epoch() == Some(epoch),
                    "Kalshi batch cancellation generation changed"
                );
                let admissible = !state
                    .barrier
                    .lock()
                    .expect("settlement barrier lock")
                    .is_blocked();
                let mut resolved = Vec::new();

                for child in &mut self.mutations {
                    if let Some(current) = state.orders.get(&child.order.client_order_id()) {
                        anyhow::ensure!(
                            current.order.instrument_id() == child.order.instrument_id()
                                && (current.order.strategy_id() == child.order.strategy_id()
                                    || current.order.strategy_id().is_external())
                                && child
                                    .order
                                    .venue_order_id()
                                    .is_none_or(|id| Some(id) == current.order.venue_order_id()),
                            "Kalshi batch cancellation private identity mismatch"
                        );

                        if current.order.is_closed() {
                            resolved.push(child.order.client_order_id());
                        } else if current.order.venue_order_id().is_some()
                            && !current.order.strategy_id().is_external()
                        {
                            child.order = current.order.clone();
                        }
                    }
                }

                for id in &resolved {
                    state.mutations.remove(id);
                }

                (
                    admissible
                        && self
                            .mutations
                            .iter()
                            .any(|child| child.order.venue_order_id().is_some()),
                    resolved,
                )
            };

            self.mutations
                .retain(|child| !resolved.contains(&child.order.client_order_id()));

            if prepared || self.mutations.is_empty() {
                return Ok(size);
            }

            nautilus_network::dst::time::sleep(RECOVERY_POLL_INTERVAL).await;
        }
    }
}

async fn submit_orders(chunk: &[Submission], epoch: Option<(u64, u64)>) -> bool {
    let first = &chunk[0];
    let Some(epoch) = epoch.filter(|epoch| {
        first.ws_client.connection_epoch() == Some(*epoch) && !first.cancellation.is_cancelled()
    }) else {
        reject_submissions(chunk, submit::NOT_SENT_REASON);
        return false;
    };

    // Close reduce-only admission independently of the recovery state
    let admission = BatchAdmissionBlock::new(first);

    let request = BatchCreateRequest {
        orders: chunk.iter().map(|child| child.request.clone()).collect(),
    };

    let http = submit::transport(
        &first.http,
        &first.state,
        &first.ws_client,
        &first.cancellation,
        epoch,
        None,
    );

    let result = http.create_batch(&request, false).await;
    resolve_submissions(chunk, result, &admission)
}

struct BatchAdmissionBlock<'a>(&'a Submission);

impl<'a> BatchAdmissionBlock<'a> {
    fn new(first: &'a Submission) -> Self {
        first
            .state
            .lock()
            .expect("private state lock is not poisoned")
            .batches_blocking_admission
            .insert(first.order.client_order_id());
        Self(first)
    }

    fn defer_to_recovery(&self) {
        let first = self.0;
        let state = first
            .state
            .lock()
            .expect("private state lock is not poisoned");

        // A completed recovery may already have superseded this batch's admission block
        if state
            .batches_blocking_admission
            .contains(&first.order.client_order_id())
        {
            first.ready.store(false, Ordering::Release);
        }
    }
}

impl Drop for BatchAdmissionBlock<'_> {
    fn drop(&mut self) {
        let first = self.0;
        first
            .state
            .lock()
            .expect("private state lock is not poisoned")
            .batches_blocking_admission
            .remove(&first.order.client_order_id());
    }
}

fn resolve_submissions(
    chunk: &[Submission],
    result: Result<BatchCreateResponse, KalshiHttpError>,
    admission: &BatchAdmissionBlock<'_>,
) -> bool {
    let first = &chunk[0];

    if result.as_ref().is_err_and(|e| e.is_rate_limited()) {
        reject_submissions(chunk, submit::RATE_LIMITED_REASON);
        return true;
    }

    admission.defer_to_recovery();

    let response = match result {
        Ok(response) => response,
        Err(e) => {
            if matches!(submit::classify_failure(&e), CommandFailure::NotSent(_)) {
                let reason = submit::rejection_reason(&e);
                reject_submissions(chunk, &reason);
            } else {
                first.invalidate();
                log::warn!("Kalshi batch submission requires recovery: {e}");
            }

            let _ = first.refresh.send(PrivateStreamCommand::Refresh);
            return false;
        }
    };

    let identities = correlate(&response.orders, |item| match &item.client_order_id {
        Field::Value(id) => Some(id.as_str()),
        _ => None,
    });

    let venue_ids = correlate(&response.orders, |item| match &item.order_id {
        Field::Value(id) => Some(id.as_str()),
        _ => None,
    });

    let mut complete = true;

    for child in chunk {
        let id = child.order.client_order_id().to_string();

        let Some(item) = identities.get(id.as_str()).copied().flatten() else {
            complete = false;
            continue;
        };

        let unique = matches!(&item.order_id, Field::Value(id)
            if venue_ids.get(id.as_str()).copied().flatten().is_some());

        complete &= resolve_submission(child, item, unique);
    }

    if !complete {
        first.invalidate();
        log::warn!("Kalshi batch submission contains unresolved item outcomes");
    }

    let _ = first.refresh.send(PrivateStreamCommand::Refresh);
    complete
}

fn reject_submissions(chunk: &[Submission], reason: &str) {
    for child in chunk {
        child.reject(reason, false);
    }
}

fn resolve_submission(child: &Submission, item: &BatchCreateOrder, unique: bool) -> bool {
    if let Field::Value(error) = &item.error {
        if matches!(&item.order_id, Field::Value(id) if !id.is_empty())
            || matches!(item.ts_ms, Field::Value(_))
            || matches!(item.fill_count, Field::Value(_))
            || matches!(item.remaining_count, Field::Value(_))
        {
            return false;
        }

        let due_post_only = submit::post_only_error(error);

        let code = if due_post_only {
            "post_only_cross"
        } else {
            match &error.code {
                Field::Value(code) => code.as_str(),
                _ => "",
            }
        };

        let Some(reason) = submit::rejection_code(code) else {
            return false;
        };

        child.reject(reason, due_post_only);
        return true;
    }

    if !unique {
        return false;
    }

    match acknowledgement(item) {
        Ok(ack) => child.resolve(Ok(ack)),
        Err(_) => false,
    }
}

async fn cancel_chunks(mutations: &[Mutation], size: usize, epoch: (u64, u64)) -> bool {
    for (index, chunk) in mutations.chunks(size).enumerate() {
        if !cancel_orders(chunk, epoch).await {
            reject_cancellations(&mutations[((index + 1) * size).min(mutations.len())..]);
            return false;
        }
    }

    true
}

fn reject_cancellations(mutations: &[Mutation]) {
    for child in mutations {
        child.reject_validation(submit::NOT_SENT_REASON);
    }
}

async fn cancel_orders(chunk: &[Mutation], epoch: (u64, u64)) -> bool {
    let first = &chunk[0];
    let admitted = tokio::select! {
        biased;
        () = first.cancellation.cancelled() => Err(anyhow::anyhow!("Kalshi batch cancel stopped before dispatch")),
        result = prepare_cancellations(chunk, epoch) => result,
    };

    let chunk = match admitted {
        Ok(chunk) => chunk,
        Err(e) => {
            for child in chunk {
                child.reject_validation(&e.to_string());
            }

            return false;
        }
    };

    if chunk.is_empty() {
        return true;
    }

    let request = BatchCancelRequest {
        orders: chunk
            .iter()
            .map(|child| CancelOrderRequest {
                order_id: child
                    .order
                    .venue_order_id()
                    .expect("prepared cancellation identity")
                    .to_string(),
                subaccount: child.subaccount,
                exchange_index: child.shard,
                market_ticker: Some(child.order.instrument_id().symbol.to_string()),
            })
            .collect(),
    };

    let http = submit::transport(
        &first.http,
        &first.state,
        &first.ws_client,
        &first.cancellation,
        epoch,
        None,
    );

    let result = http.cancel_batch(&request, false).await;
    let complete = resolve_cancellations(&chunk, result);
    let _ = first.refresh.send(PrivateStreamCommand::Refresh);
    complete
}

async fn prepare_cancellations(
    chunk: &[Mutation],
    epoch: (u64, u64),
) -> anyhow::Result<Vec<&Mutation>> {
    loop {
        if let Some(prepared) = admit_cancellations(chunk, epoch)? {
            return Ok(prepared);
        }

        nautilus_network::dst::time::sleep(RECOVERY_POLL_INTERVAL).await;
    }
}

fn admit_cancellations(
    chunk: &[Mutation],
    epoch: (u64, u64),
) -> anyhow::Result<Option<Vec<&Mutation>>> {
    let first = &chunk[0];
    let mut state = first
        .state
        .lock()
        .expect("private state lock is not poisoned");
    anyhow::ensure!(
        !first.cancellation.is_cancelled() && first.ws_client.connection_epoch() == Some(epoch),
        "Kalshi batch cancel generation changed"
    );
    let admissible = !state
        .barrier
        .lock()
        .expect("settlement barrier lock")
        .is_blocked();

    if !admissible {
        return Ok(None);
    }

    let mut prepared = Vec::with_capacity(chunk.len());

    for child in chunk {
        let order = &state
            .orders
            .get(&child.order.client_order_id())
            .context("Kalshi cancellation context missing")?
            .order;
        anyhow::ensure!(
            order.venue_order_id() == child.order.venue_order_id(),
            "Kalshi batch cancellation identity or state changed"
        );

        if order.is_closed() {
            state.mutations.remove(&child.order.client_order_id());
        } else {
            prepared.push(child);
        }
    }

    for child in &prepared {
        child.mark_dispatched(&mut state, None)?;
    }

    Ok(Some(prepared))
}

fn resolve_cancellations(
    chunk: &[&Mutation],
    result: Result<BatchCancelResponse, KalshiHttpError>,
) -> bool {
    let response = match result {
        Ok(response) => response,
        Err(e) => {
            if matches!(submit::classify_failure(&e), CommandFailure::NotSent(_)) {
                for child in chunk {
                    child.reject_validation(&submit::rejection_reason(&e));
                }
            } else {
                log::warn!("Kalshi batch cancellation requires recovery: {e}");
            }

            return false;
        }
    };

    let identities = correlate(&response.orders, |item| Some(item.order_id.as_str()));
    let mut complete = true;

    for child in chunk {
        let id = child
            .order
            .venue_order_id()
            .expect("prepared cancellation identity");

        let Some(item) = identities.get(id.as_str()).copied().flatten() else {
            complete = false;
            continue;
        };

        complete &= resolve_cancellation(child, item);
    }

    if !complete {
        log::warn!("Kalshi batch cancellation contains unresolved item outcomes");
    }

    complete
}

fn resolve_cancellation(child: &Mutation, item: &BatchCancelOrder) -> bool {
    if matches!(&item.client_order_id, Field::Value(id)
        if id != child.order.client_order_id().as_str())
    {
        return false;
    }

    if let Field::Value(error) = &item.error {
        if matches!(item.ts_ms, Field::Value(_)) || !item.reduced_by.0.is_zero() {
            return false;
        }

        let code = match &error.code {
            Field::Value(code) => code.as_str(),
            _ => "",
        };

        let Some(reason) = submit::rejection_code(code) else {
            return false;
        };

        child.reject(reason);
        return true;
    }

    let Field::Value(ts_ms) = item.ts_ms else {
        return false;
    };

    if item.reduced_by.0 < Decimal::ZERO || item.reduced_by.0.normalize().scale() > 2 {
        return false;
    }

    let client_id = if item.client_order_id == Field::Null {
        &Field::Missing
    } else {
        &item.client_order_id
    };

    if let Err(e) = child.acknowledge(&item.order_id, client_id, ts_ms, None) {
        log::warn!("Kalshi batch cancellation requires recovery: {e}");
        return false;
    }

    true
}

fn acknowledgement(result: &BatchCreateOrder) -> anyhow::Result<CreateOrderResponse> {
    let (
        Field::Value(order_id),
        Field::Value(fill_count),
        Field::Value(remaining_count),
        Field::Value(ts_ms),
    ) = (
        &result.order_id,
        result.fill_count.clone(),
        result.remaining_count.clone(),
        result.ts_ms.clone(),
    )
    else {
        anyhow::bail!("incomplete Kalshi batch acknowledgement");
    };

    anyhow::ensure!(!order_id.is_empty(), "empty Kalshi batch venue identity");
    Ok(CreateOrderResponse {
        order_id: order_id.clone(),
        fill_count,
        remaining_count,
        ts_ms,
        client_order_id: result.client_order_id.clone(),
        average_fill_price: result.average_fill_price.clone(),
        average_fee_paid: result.average_fee_paid.clone(),
    })
}

fn correlate<'a, T>(
    items: &'a [T],
    identity: impl Fn(&'a T) -> Option<&'a str>,
) -> HashMap<&'a str, Option<&'a T>> {
    let mut results = HashMap::with_capacity(items.len());
    for item in items {
        if let Some(id) = identity(item) {
            results
                .entry(id)
                .and_modify(|entry| *entry = None)
                .or_insert(Some(item));
        }
    }

    results
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use nautilus_common::messages::ExecutionEvent;
    use nautilus_model::events::OrderEventAny;
    use rstest::rstest;

    use super::*;
    use crate::execution::{
        mutation::tests::pending_change,
        submit::tests::{pending, pending_with_id},
    };

    #[rstest]
    #[case::whole_request("whole")]
    #[case::missing_item("missing")]
    #[case::duplicate_item("duplicate")]
    fn ambiguous_batch_invalidates_readiness_until_account_recovery(#[case] mode: &str) {
        let (submission, mut output, _) = pending();
        submission.ready.store(true, Ordering::Release);

        submission.state.lock().unwrap().epoch = Some((3, 4));

        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut response: BatchCreateResponse =
            serde_json::from_value(fixtures["batch_create"].clone()).unwrap();
        response.orders.truncate(1);
        response.orders[0].client_order_id =
            Field::Value(submission.order.client_order_id().to_string());

        let response = match mode {
            "whole" => Err(KalshiHttpError::Status(503)),
            "missing" => {
                response.orders.clear();
                Ok(response)
            }
            "duplicate" => {
                response.orders.push(response.orders[0].clone());
                Ok(response)
            }
            _ => unreachable!(),
        };

        let chunk = [submission];
        let admission = BatchAdmissionBlock::new(&chunk[0]);

        let complete = resolve_submissions(&chunk, response, &admission);
        drop(admission);

        assert!(!complete);
        assert!(!chunk[0].ready.load(Ordering::Acquire));
        assert_eq!(chunk[0].state.lock().unwrap().epoch, None);
        assert!(output.try_recv().is_err());
    }

    #[rstest]
    #[case::healthy(true, true)]
    #[case::amendment_blocks_readiness(false, true)]
    #[case::invalidated(false, false)]
    fn whole_batch_429_rejects_every_child_and_skips_refresh(
        #[case] ready: bool,
        #[case] recovered: bool,
    ) {
        let (mut first, mut first_output, mut first_refresh) = pending();
        let (mut second, mut second_output, _) = pending();
        for submission in [&mut first, &mut second] {
            let mut state = submission.state.lock().unwrap();
            state.ledger.refresh(Decimal::ONE, HashMap::new()).unwrap();
            state
                .submit(
                    &mut submission.order,
                    Decimal::new(75, 2),
                    None,
                    &submission.emitter,
                    Some(submission.command_id),
                )
                .unwrap();
            state.epoch = Some(submission.epoch);
        }

        let chunk = [first, second];
        chunk[0].ready.store(true, Ordering::Release);
        let admission = BatchAdmissionBlock::new(&chunk[0]);
        let (mut other, _other_output, _other_refresh) = pending_with_id("overlapping-batch");
        other.state = Arc::clone(&chunk[0].state);
        other.ready = Arc::clone(&chunk[0].ready);
        let other_admission = BatchAdmissionBlock::new(&other);

        // A concurrent amendment can clear readiness without changing the epoch
        chunk[0].ready.store(ready, Ordering::Release);
        let epoch = recovered.then_some(chunk[0].epoch);
        chunk[0].state.lock().unwrap().epoch = epoch;

        assert!(resolve_submissions(
            &chunk,
            Err(KalshiHttpError::Status(429)),
            &admission,
        ));
        drop(admission);

        assert!(first_refresh.try_recv().is_err());
        assert_eq!(chunk[0].ready.load(Ordering::Acquire), ready);

        {
            let state = chunk[0].state.lock().unwrap();
            assert_eq!(state.epoch, epoch);
            assert_eq!(
                state.batches_blocking_admission,
                HashSet::from([other.order.client_order_id()])
            );
        }

        drop(other_admission);
        assert!(
            chunk[0]
                .state
                .lock()
                .unwrap()
                .batches_blocking_admission
                .is_empty()
        );

        for (submission, output) in [
            (&chunk[0], &mut first_output),
            (&chunk[1], &mut second_output),
        ] {
            let id = submission.order.client_order_id();
            let state = submission.state.lock().unwrap();
            assert_eq!(state.orders[&id].order.status(), OrderStatus::Rejected);
            assert_eq!(
                state.ledger.balance().unwrap().locked.as_decimal(),
                Decimal::ZERO
            );

            let rejected: Vec<_> = std::iter::from_fn(|| output.try_recv().ok())
                .filter_map(|event| match event {
                    ExecutionEvent::Order(OrderEventAny::Rejected(event)) => Some(event),
                    _ => None,
                })
                .collect();

            assert_eq!(rejected.len(), 1);
            assert_eq!(rejected[0].client_order_id, id);
            assert_eq!(rejected[0].reason.as_str(), "rate limited (HTTP 429)");
            assert!(!rejected[0].due_post_only);
        }
    }

    #[rstest]
    #[case::not_sent(KalshiHttpError::Canceled { dispatched: false }, true)]
    #[case::after_send(
        KalshiHttpError::AfterSend(Box::new(KalshiHttpError::Canceled { dispatched: false })),
        false
    )]
    #[case::unknown(KalshiHttpError::Status(503), false)]
    fn failed_batch_cancel_can_repeat_only_when_proven_unsent(
        #[case] e: KalshiHttpError,
        #[case] unsent: bool,
    ) {
        let (mutation, mut output) = pending_change();
        let id = mutation.command.id();
        mutation
            .mark_dispatched(&mut mutation.state.lock().unwrap(), None)
            .unwrap();

        assert!(!resolve_cancellations(&[&mutation], Err(e)));

        assert_eq!(output.try_recv().is_ok(), unsent);

        let (dispatched, pending) = {
            let state = mutation.state.lock().unwrap();

            (
                state.mutations_dispatched.contains(&id),
                state.mutations.len(),
            )
        };

        assert_eq!(dispatched, !unsent);
        assert_eq!(pending, usize::from(!unsent));
    }
}
