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

//! Tells which Nautilus order an IB order reference names.
//!
//! Other programs and the TWS user tag many orders with one reference, while the engine models one
//! order per client order ID.

use super::{core::*, order_state::TrackedIndex, parse::ib_venue_order_id};

/// An IB order reference. It names a Nautilus order only when `OrderReferences` decides so.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct OrderReference(ClientOrderId);

// This direction only gives up authority: a reference of an ID still has to be decided
impl From<ClientOrderId> for OrderReference {
    fn from(client_order_id: ClientOrderId) -> Self {
        Self(client_order_id)
    }
}

impl OrderReference {
    /// Whether the reference reads as `client_order_id`.
    pub(super) fn names(self, client_order_id: ClientOrderId) -> bool {
        self.0 == client_order_id
    }

    /// Returns the entry of `map` under the client order ID the reference reads as.
    pub(super) fn find_in<V>(self, map: &AHashMap<ClientOrderId, V>) -> Option<&V> {
        map.get(&self.0)
    }
}

/// A report `OrderReferences::identify` reads and names.
pub(super) trait IbReport {
    fn account_id(&self) -> AccountId;
    fn client_order_id_mut(&mut self) -> &mut Option<ClientOrderId>;
    fn venue_order_id(&self) -> VenueOrderId;
    /// The terms of the order the report describes, which a fill report does not state.
    fn order_terms(&self) -> Option<OrderTerms>;
}

/// What an order and a report without client and order ID have to agree on.
#[derive(Clone, Copy, Debug)]
pub(super) struct OrderTerms {
    instrument_id: InstrumentId,
    order_side: Option<OrderSide>,
    // `None` for a cached quote quantity, which IB's quantity does not show
    quantity: Option<Quantity>,
}

impl OrderTerms {
    fn agrees_with(self, report: Self) -> bool {
        self.instrument_id == report.instrument_id
            && self.order_side == report.order_side
            && self
                .quantity
                .is_none_or(|quantity| report.quantity == Some(quantity))
    }
}

impl IbReport for OrderStatusReport {
    fn account_id(&self) -> AccountId {
        self.account_id
    }

    fn client_order_id_mut(&mut self) -> &mut Option<ClientOrderId> {
        &mut self.client_order_id
    }

    fn venue_order_id(&self) -> VenueOrderId {
        self.venue_order_id
    }

    fn order_terms(&self) -> Option<OrderTerms> {
        Some(OrderTerms {
            instrument_id: self.instrument_id,
            order_side: self.order_side,
            quantity: Some(self.quantity),
        })
    }
}

impl IbReport for FillReport {
    fn account_id(&self) -> AccountId {
        self.account_id
    }

    fn client_order_id_mut(&mut self) -> &mut Option<ClientOrderId> {
        &mut self.client_order_id
    }

    fn venue_order_id(&self) -> VenueOrderId {
        self.venue_order_id
    }

    fn order_terms(&self) -> Option<OrderTerms> {
        None
    }
}

/// A report built from IB data whose order is not identified, so it has no client order ID and
/// cannot be sent.
#[derive(Clone, Debug)]
pub(super) struct Unidentified<R> {
    report: R,
    reference: Option<OrderReference>,
    // The API client ID and order ID of the IB row, `None` for a row that carries neither
    route: Option<(i32, i32)>,
}

impl<R: IbReport> Unidentified<R> {
    /// Takes the client order ID `report` was built with as its order reference.
    pub(super) fn new(mut report: R, route: (i32, i32)) -> Self {
        let reference = report
            .client_order_id_mut()
            .take()
            .map(OrderReference::from);
        Self {
            report,
            reference,
            route: Some(route),
        }
    }

    pub(super) fn report(&self) -> &R {
        &self.report
    }

    pub(super) fn report_mut(&mut self) -> &mut R {
        &mut self.report
    }

    pub(super) fn set_reference(&mut self, reference: Option<OrderReference>) {
        self.reference = reference;
    }

    pub(super) fn set_route(&mut self, route: Option<(i32, i32)>) {
        self.route = route;
    }

    /// Returns the report under `client_order_id`, for an order known without its reference.
    pub(super) fn named(self, client_order_id: ClientOrderId) -> R {
        self.into_report(Some(client_order_id))
    }

    fn into_report(mut self, client_order_id: Option<ClientOrderId>) -> R {
        *self.report.client_order_id_mut() = client_order_id;
        self.report
    }

    fn row(&self) -> Row {
        Row {
            account_id: self.report.account_id(),
            reference: self.reference.map(|reference| reference.0),
            venue_order_id: self.report.venue_order_id(),
            route: self.route,
            terms: self.report.order_terms(),
        }
    }
}

// What `OrderReferences::identify` decides a report by
struct Row {
    account_id: AccountId,
    reference: Option<ClientOrderId>,
    venue_order_id: VenueOrderId,
    route: Option<(i32, i32)>,
    terms: Option<OrderTerms>,
}

// The permanent IDs one call shows with a reference, each with its API client ID and order ID
// when a row or execution has them and rule 1 does not give the permanent ID to an order
type ShownPermIds = AHashMap<VenueOrderId, Option<(i32, i32)>>;

// What the tracked and cached orders with one client order ID are known by
#[derive(Default)]
struct OwnOrder {
    perm_ids: AHashSet<VenueOrderId>,
    order_ids: AHashSet<i32>,
    // Only a submission under way holds the ID, so no IB row is of this order yet
    unsent: bool,
    // The cached order's
    terms: Option<OrderTerms>,
}

impl OwnOrder {
    fn find(
        client_order_id: ClientOrderId,
        owner: Option<&ReferenceOwner>,
        tracked: Option<&TrackedIndex<'_>>,
    ) -> Option<Self> {
        let mut own = Self::default();
        let mut found = false;

        if let Some(ReferenceOwner::Cached(cached)) = owner {
            found = true;
            own.terms = Some(cached.terms);

            if let Some(venue_order_id) = cached.venue_order_id {
                match IbOrderSelector::from_venue_order_id(&venue_order_id) {
                    Ok(IbOrderSelector::PermId(_)) => {
                        own.perm_ids.insert(venue_order_id);
                    }
                    Ok(IbOrderSelector::OrderId(order_id)) => {
                        own.order_ids.insert(order_id);
                    }
                    Err(_) => {}
                }
            }
        }

        if let Some(tracked) = tracked {
            let orders = tracked.orders_with_client_order_id(client_order_id);
            own.unsent = orders.is_empty()
                && tracked
                    .state
                    .awaiting_submission
                    .contains_key(&client_order_id);
            found |= own.unsent || !orders.is_empty();

            for &(order_id, order) in orders {
                if order.perm_id > 0 {
                    own.perm_ids.insert(ib_venue_order_id(0, order.perm_id));
                }
                own.order_ids.extend(order_id);
            }

            if let Some(&order_id) = tracked.state.order_id_map.get(&client_order_id) {
                found = true;
                own.order_ids.insert(order_id);
            }
        }
        found.then_some(own)
    }

    // Whether `row`, whose reference reads as this order's ID, can be this order
    fn is_shown_by(
        &self,
        row: &Row,
        client_id: Option<i32>,
        executions: &AHashMap<VenueOrderId, (i32, i32)>,
        shown: Option<&ShownPermIds>,
    ) -> bool {
        if self.unsent {
            return false;
        }

        if !self.perm_ids.is_empty() {
            return !is_permanent(&row.venue_order_id)
                || self.perm_ids.contains(&row.venue_order_id);
        }

        match row
            .route
            .or_else(|| executions.get(&row.venue_order_id).copied())
        {
            Some((row_client_id, order_id)) if !self.order_ids.is_empty() => {
                self.order_ids.contains(&order_id)
                    && self.takes_order_id(row_client_id, client_id, shown)
            }
            Some((row_client_id, _)) => client_id.is_none_or(|id| id == row_client_id),
            None => {
                shown.is_none_or(|perm_ids| perm_ids.len() <= 1)
                    && self
                        .terms
                        .zip(row.terms)
                        .is_some_and(|(own, row)| own.agrees_with(row))
            }
        }
    }

    // IB can list this order's API order ID under two permanent IDs. Only the one of this client
    // is then this order's, and neither when this client has none or both
    fn takes_order_id(
        &self,
        row_client_id: i32,
        client_id: Option<i32>,
        shown: Option<&ShownPermIds>,
    ) -> bool {
        let mut perm_ids = 0;
        let mut perm_ids_of_client = 0;

        let routes = shown.into_iter().flat_map(|shown| shown.values().flatten());

        for &(shown_client_id, order_id) in routes {
            if self.order_ids.contains(&order_id) {
                perm_ids += 1;
                perm_ids_of_client += usize::from(client_id == Some(shown_client_id));
            }
        }
        perm_ids <= 1 || (client_id == Some(row_client_id) && perm_ids_of_client == 1)
    }
}

/// The order each reference names, shared by the report requests and the order update stream.
#[derive(Clone, Debug, Default)]
pub(super) struct OrderReferences(Arc<Mutex<AHashMap<ClientOrderId, ReferenceOwner>>>);

#[derive(Debug)]
enum ReferenceOwner {
    // The cached order with this client order ID
    Cached(CachedOrder),
    // The one permanent venue order ID IB has reported with the reference
    Reported(VenueOrderId),
    Shared,
}

#[derive(Debug)]
struct CachedOrder {
    // Once known
    venue_order_id: Option<VenueOrderId>,
    account_id: Option<AccountId>,
    terms: OrderTerms,
}

impl OrderReferences {
    /// Records a cached order, which keeps its client order ID.
    pub(super) fn bind_cached(&self, order: &OrderAny) {
        let cached = CachedOrder {
            venue_order_id: order.venue_order_id(),
            account_id: order.account_id(),
            terms: OrderTerms {
                instrument_id: order.instrument_id(),
                order_side: Some(order.order_side()),
                quantity: (!order.is_quote_quantity()).then(|| order.quantity()),
            },
        };
        self.0
            .lock()
            .insert(order.client_order_id(), ReferenceOwner::Cached(cached));
    }

    /// Returns each report under the client order ID of its IB order, or without one.
    ///
    /// The first rule that applies decides a report:
    ///
    /// 1. A tracked or cached order has the report's permanent ID: the report takes its ID.
    /// 2. The reference is the client order ID of a tracked or cached order: the report takes that
    ///    ID unless it shows another order. Once a permanent ID of the order is known, another
    ///    permanent ID shows another order. Until then, the report must carry the order's API
    ///    order ID, or this client's ID while the order ID is unknown. When the call shows that
    ///    order ID under two permanent IDs, only this client's report takes the ID. A report
    ///    that carries neither takes them from an execution with its permanent ID, and without
    ///    one it takes the ID while the reference has one permanent ID and the report has the
    ///    cached order's instrument, side, and quantity. An order still being submitted has no
    ///    report yet, so its reference names none.
    /// 3. Otherwise the reference names the only permanent ID IB has reported with it.
    ///
    /// All reports of one call count before any is decided. Without `tracked`, only cached orders
    /// are known, and no client ID rules a report out.
    pub(super) fn identify(
        &self,
        tracked: Option<&OrderTrackerState>,
        orders: Vec<Unidentified<OrderStatusReport>>,
        fills: Vec<Unidentified<FillReport>>,
    ) -> (Vec<OrderStatusReport>, Vec<FillReport>) {
        let executions = fills
            .iter()
            .filter_map(|fill| Some((fill.report.venue_order_id, fill.route?)))
            .collect();
        let rows: Vec<Row> = orders
            .iter()
            .map(Unidentified::row)
            .chain(fills.iter().map(Unidentified::row))
            .collect();
        let mut names = self.name_rows(tracked, &rows, &executions).into_iter();
        let orders = orders
            .into_iter()
            .zip(&mut names)
            .map(|(order, name)| order.into_report(name))
            .collect();
        let fills = fills
            .into_iter()
            .zip(names)
            .map(|(fill, name)| fill.into_report(name))
            .collect();
        (orders, fills)
    }

    fn name_rows(
        &self,
        tracked: Option<&OrderTrackerState>,
        rows: &[Row],
        executions: &AHashMap<VenueOrderId, (i32, i32)>,
    ) -> Vec<Option<ClientOrderId>> {
        let tracked = tracked.map(OrderTrackerState::index);
        let tracked = tracked.as_ref();
        let mut owners = self.0.lock();
        // Built for the first row whose permanent ID the tracker does not know
        let mut cached = None;
        let known: Vec<Option<ClientOrderId>> = rows
            .iter()
            .map(|row| {
                let Ok(IbOrderSelector::PermId(perm_id)) =
                    IbOrderSelector::from_venue_order_id(&row.venue_order_id)
                else {
                    return None;
                };
                tracked
                    .and_then(|tracked| tracked.client_order_id_by_perm_id(perm_id))
                    .or_else(|| {
                        cached
                            .get_or_insert_with(|| cached_by_perm_id(&owners))
                            .get(&(row.account_id, row.venue_order_id))
                            .copied()
                    })
            })
            .collect();
        let mut shown: AHashMap<ClientOrderId, ShownPermIds> = AHashMap::new();

        for (row, known) in rows.iter().zip(&known) {
            if let Some(reference) = row.reference
                && is_permanent(&row.venue_order_id)
            {
                let route = shown
                    .entry(reference)
                    .or_default()
                    .entry(row.venue_order_id)
                    .or_default();

                if known.is_none() {
                    *route = route
                        .or(row.route)
                        .or_else(|| executions.get(&row.venue_order_id).copied());
                }
            }
        }

        for (&reference, perm_ids) in &shown {
            if OwnOrder::find(reference, owners.get(&reference), tracked).is_some() {
                continue;
            }

            for venue_order_id in perm_ids.keys() {
                let owner = owners
                    .entry(reference)
                    .or_insert(ReferenceOwner::Reported(*venue_order_id));

                if matches!(owner, ReferenceOwner::Reported(reported) if reported != venue_order_id)
                {
                    *owner = ReferenceOwner::Shared;
                }
            }
        }

        rows.iter()
            .zip(known)
            .map(|(row, known)| {
                if known.is_some() {
                    return known;
                }
                let reference = row.reference?;
                let owner = owners.get(&reference);
                let identifies = match OwnOrder::find(reference, owner, tracked) {
                    Some(own) => own.is_shown_by(
                        row,
                        tracked.map(|tracked| tracked.state.client_id),
                        executions,
                        shown.get(&reference),
                    ),
                    None => match owner {
                        Some(ReferenceOwner::Reported(owned)) => {
                            !is_permanent(&row.venue_order_id) || *owned == row.venue_order_id
                        }
                        Some(ReferenceOwner::Shared) => !is_permanent(&row.venue_order_id),
                        Some(ReferenceOwner::Cached(_)) | None => true,
                    },
                };
                identifies.then_some(reference)
            })
            .collect()
    }
}

// The cached orders with a permanent venue order ID, by account and that ID
fn cached_by_perm_id(
    owners: &AHashMap<ClientOrderId, ReferenceOwner>,
) -> AHashMap<(AccountId, VenueOrderId), ClientOrderId> {
    owners
        .iter()
        .filter_map(|(client_order_id, owner)| {
            let ReferenceOwner::Cached(cached) = owner else {
                return None;
            };
            let venue_order_id = cached.venue_order_id.filter(is_permanent)?;
            Some(((cached.account_id?, venue_order_id), *client_order_id))
        })
        .collect()
}

// An order without a permanent ID yet reports its API order ID, which proves no other order
fn is_permanent(venue_order_id: &VenueOrderId) -> bool {
    matches!(
        IbOrderSelector::from_venue_order_id(venue_order_id),
        Ok(IbOrderSelector::PermId(_))
    )
}
