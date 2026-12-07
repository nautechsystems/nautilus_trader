// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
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

use nautilus_common::{
    actor::{self, CallbackDispatchError},
    live::dst,
};

const CALLBACK_DRAIN_BUDGET: usize = 1024;

pub(crate) async fn drain_callbacks() -> Result<bool, CallbackDispatchError> {
    drain_callbacks_observed(|| || {}).await
}

pub(crate) async fn drain_callbacks_observed<F: FnOnce()>(
    start: impl FnOnce() -> F,
) -> Result<bool, CallbackDispatchError> {
    let pending = actor::drain_callbacks_observed(CALLBACK_DRAIN_BUDGET, start)?;
    if pending {
        dst::task::yield_now().await;
    }

    Ok(pending)
}

// Callers must release engine, client, and cache borrows first
pub(crate) fn drain_callback_batch() -> Result<bool, CallbackDispatchError> {
    actor::drain_callbacks(CALLBACK_DRAIN_BUDGET)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::RefCell;

    use super::*;

    #[rstest::rstest]
    #[tokio::test]
    async fn test_drain_callbacks_observes_failure_and_skips_empty_pass() {
        actor::clear_callbacks().unwrap();
        let observed = RefCell::new(Vec::new());
        let start = || {
            observed.borrow_mut().push("start");
            || observed.borrow_mut().push("finish")
        };

        let empty = drain_callbacks_observed(start).await;
        let idle_observations = observed.borrow().len();

        latch_callback_failure();
        let failed = drain_callbacks_observed(start).await;
        actor::clear_callbacks().unwrap();

        assert_eq!(
            (empty, idle_observations, failed, observed.into_inner()),
            (
                Ok(false),
                0,
                Err(CallbackDispatchError::DeliveryUnwound),
                vec!["start", "finish"],
            ),
        );
    }

    pub(crate) fn latch_callback_failure() {
        struct DrainOnDrop;

        impl Drop for DrainOnDrop {
            fn drop(&mut self) {
                assert_eq!(actor::drain_callbacks(1), Ok(false));
            }
        }

        let result = std::panic::catch_unwind(|| {
            let _drain = DrainOnDrop;
            panic!("simulated callback unwind");
        });

        assert!(result.is_err());
        assert_eq!(
            actor::callback_failure(),
            Some(CallbackDispatchError::DeliveryUnwound)
        );
    }
}
