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

use ahash::AHashMap;
use nautilus_core::{DurationNanos, UUID4};
use nautilus_model::{
    enums::{OrderSide, OrderType},
    identifiers::{AccountId, ClientOrderId, InstrumentId, VenueOrderId},
    reports::OrderStatusReport,
};

use super::models::BybitOrder;

pub(crate) const TERMINAL_ORDER_HISTORY_RETENTION: DurationNanos = DurationNanos::from_hours(24);

pub(crate) type SpotOrderTypeResolver<'a> =
    dyn Fn(&BybitOrder, AccountId, InstrumentId) -> anyhow::Result<Option<OrderType>> + Sync + 'a;

#[derive(Clone, Copy)]
pub(crate) struct ReconciliationOrderIdentity {
    pub(crate) account_id: AccountId,
    pub(crate) instrument_id: Option<InstrumentId>,
    pub(crate) client_order_id: Option<ClientOrderId>,
    pub(crate) side: Option<OrderSide>,
}

pub(crate) struct ReportRead<T> {
    pub(crate) reports: Vec<T>,
    pub(crate) historical_incomplete: bool,
    pub(crate) historical_error: Option<anyhow::Error>,
    pub(crate) order_identities: Vec<(VenueOrderId, ReconciliationOrderIdentity)>,
    pub(crate) spot_order_type_projections: AHashMap<UUID4, Option<Box<OrderStatusReport>>>,
}

impl<T> ReportRead<T> {
    pub(crate) fn new() -> Self {
        Self {
            reports: Vec::new(),
            historical_incomplete: false,
            historical_error: None,
            order_identities: Vec::new(),
            spot_order_type_projections: AHashMap::new(),
        }
    }

    pub(crate) fn append(&mut self, mut other: Self) {
        self.reports.append(&mut other.reports);
        self.order_identities.append(&mut other.order_identities);
        self.spot_order_type_projections
            .extend(other.spot_order_type_projections);
        self.historical_incomplete |= other.historical_incomplete;
        if self.historical_error.is_none() {
            self.historical_error = other.historical_error;
        }
    }

    pub(crate) fn record_historical_error(&mut self, error: anyhow::Error) {
        log::warn!("Bybit history is incomplete: {error:#}");
        self.historical_incomplete = true;
        self.historical_error.get_or_insert(error);
    }

    pub(crate) fn record_historical_miss(&mut self, instrument_id: InstrumentId) {
        log::warn!(
            "Instrument {instrument_id} missing from reconciliation cache, history is incomplete"
        );
        self.historical_incomplete = true;
    }

    pub(crate) fn observe_order(
        &mut self,
        venue_order_id: &str,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
        client_order_id: Option<&str>,
        side: Option<OrderSide>,
    ) {
        let Ok(venue_order_id) = VenueOrderId::new_checked(venue_order_id) else {
            return;
        };

        let identity = ReconciliationOrderIdentity {
            account_id,
            instrument_id,
            client_order_id: client_order_id.and_then(|id| ClientOrderId::new_checked(id).ok()),
            side,
        };

        self.order_identities.push((venue_order_id, identity));
    }

    pub(crate) fn into_reports(self) -> anyhow::Result<Vec<T>> {
        if let Some(e) = self.historical_error {
            return Err(e);
        }

        anyhow::ensure!(
            !self.historical_incomplete,
            "in-scope historical instruments missing from reconciliation cache"
        );
        Ok(self.reports)
    }
}

pub(crate) fn instrument_in_scope(
    instrument_id: InstrumentId,
    load_ids: Option<&[InstrumentId]>,
) -> bool {
    load_ids.is_none_or(|ids| ids.is_empty() || ids.contains(&instrument_id))
}

pub(crate) fn millis_in_window(
    value: &str,
    start: Option<i64>,
    end: Option<i64>,
) -> anyhow::Result<bool> {
    if start.is_none() && end.is_none() {
        return Ok(true);
    }

    let millis = value.parse::<i64>()?;
    Ok(start.is_none_or(|start| millis >= start) && end.is_none_or(|end| millis <= end))
}
