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

use nautilus_model::identifiers::InstrumentId;
use rstest::rstest;

use super::{
    AdapterFixture, CommandFields,
    SubscriptionShape::{
        self, Bars, BookDeltas, BookDepth, FundingRates, IndexPrices, Instrument, InstrumentClose,
        InstrumentStatus, MarkPrices, OptionGreeks, Quotes, Trades,
    },
    first_id, second_id, subscribe_json, third_id, unsubscribe_json,
};
use crate::common::mocks::MockSubscribeFailure;

#[rstest]
fn test_overlapping_batches_dispatch_missing_members_and_release_by_owner(
    #[values(
        Instrument,
        BookDeltas,
        BookDepth,
        Quotes,
        Trades,
        Bars,
        MarkPrices,
        IndexPrices,
        FundingRates,
        InstrumentStatus,
        InstrumentClose,
        OptionGreeks
    )]
    shape: SubscriptionShape,
) {
    let mut fixture = AdapterFixture::new();
    let (first, second, third) = (first_id(), second_id(), third_id());
    let first_owner = CommandFields::acquisition(11, 37);
    let second_owner = CommandFields::acquisition(13, 59);
    let release = CommandFields::release(17);
    let final_release = CommandFields::release(19);

    fixture.subscribe(shape, &[second, first, second], &first_owner);
    fixture.subscribe(shape, &[second, first, second], &first_owner);
    fixture.subscribe(shape, &[second, third], &second_owner);

    let mut expected = vec![
        subscribe_json(shape, &[second, first], &first_owner),
        subscribe_json(shape, &[third], &second_owner),
    ];
    assert_eq!(fixture.tracked(), shape.members(&[first, second, third]));
    assert_eq!(fixture.recorded(), expected);

    fixture.unsubscribe(shape, &[second, first], &release);
    expected.push(unsubscribe_json(
        shape,
        &[first],
        &first_owner.released_by(&release),
    ));
    assert_eq!(fixture.tracked(), shape.members(&[second, third]));
    assert_eq!(fixture.recorded(), expected);

    fixture.unsubscribe(shape, &[second, third], &final_release);
    expected.extend([
        unsubscribe_json(shape, &[second], &first_owner.released_by(&final_release)),
        unsubscribe_json(shape, &[third], &second_owner.released_by(&final_release)),
    ]);
    assert_eq!(fixture.tracked(), shape.members(&[]));
    assert_eq!(fixture.recorded(), expected);
}

#[rstest]
fn test_release_spanning_acquisitions_dispatches_each_separately(
    #[values(
        Instrument,
        BookDeltas,
        BookDepth,
        Quotes,
        Trades,
        Bars,
        MarkPrices,
        IndexPrices,
        FundingRates,
        InstrumentStatus,
        InstrumentClose,
        OptionGreeks
    )]
    shape: SubscriptionShape,
) {
    let mut fixture = AdapterFixture::new();
    let (first, second) = (first_id(), second_id());

    // Equal params leave the acquisition identity as the only reason to keep releases apart
    let first_owner = CommandFields::acquisition(11, 37);
    let second_owner = CommandFields::acquisition(13, 37);
    let release = CommandFields::release(17);

    fixture.subscribe(shape, &[first], &first_owner);
    fixture.subscribe(shape, &[second], &second_owner);
    fixture.unsubscribe(shape, &[first, second], &release);

    assert_eq!(fixture.tracked(), shape.members(&[]));
    assert_eq!(
        fixture.recorded(),
        vec![
            subscribe_json(shape, &[first], &first_owner),
            subscribe_json(shape, &[second], &second_owner),
            unsubscribe_json(shape, &[first], &first_owner.released_by(&release)),
            unsubscribe_json(shape, &[second], &second_owner.released_by(&release)),
        ]
    );
}

#[rstest]
fn test_failed_batch_release_retries_original_route(
    #[values(
        Instrument,
        BookDeltas,
        BookDepth,
        Quotes,
        Trades,
        Bars,
        MarkPrices,
        IndexPrices,
        FundingRates,
        InstrumentStatus,
        InstrumentClose,
        OptionGreeks
    )]
    shape: SubscriptionShape,
) {
    let mut fixture = AdapterFixture::with_client(|client| {
        client.with_unsubscribe_failure(MockSubscribeFailure::Any)
    });

    let (first, second) = (first_id(), second_id());
    let acquisition = CommandFields::acquisition(11, 37);
    let retry = CommandFields::release(17);

    fixture.subscribe(shape, &[second, first], &acquisition);
    fixture.unsubscribe(shape, &[first, second], &CommandFields::release(13));
    assert_eq!(fixture.tracked(), shape.members(&[first, second]));
    assert_eq!(
        fixture.recorded(),
        vec![subscribe_json(shape, &[second, first], &acquisition)]
    );

    fixture.unsubscribe(shape, &[first, second], &retry);
    assert_eq!(fixture.tracked(), shape.members(&[]));
    assert_eq!(
        fixture.recorded(),
        vec![
            subscribe_json(shape, &[second, first], &acquisition),
            unsubscribe_json(shape, &[first, second], &acquisition.released_by(&retry)),
        ]
    );
}

#[rstest]
fn test_failed_batch_release_preserves_shared_member(
    #[values(
        Instrument,
        BookDeltas,
        BookDepth,
        Quotes,
        Trades,
        Bars,
        MarkPrices,
        IndexPrices,
        FundingRates,
        InstrumentStatus,
        InstrumentClose,
        OptionGreeks
    )]
    shape: SubscriptionShape,
    #[values(false, true)] shared_first: bool,
    #[values(false, true)] retry_first: bool,
) {
    let mut fixture = AdapterFixture::with_client(|client| {
        client.with_unsubscribe_failure(MockSubscribeFailure::Any)
    });

    let (sole, shared) = (first_id(), second_id());
    let sole_owner = CommandFields::acquisition(11, 37);
    let shared_owner = CommandFields::acquisition(13, 59);
    let retry = CommandFields::release(23);
    let final_release = CommandFields::release(29);

    fixture.subscribe(shape, &[sole], &sole_owner);
    fixture.subscribe(shape, &[shared], &shared_owner);
    fixture.subscribe(shape, &[shared], &CommandFields::acquisition(17, 61));

    let ids = if shared_first {
        [shared, sole]
    } else {
        [sole, shared]
    };

    fixture.unsubscribe(shape, &ids, &CommandFields::release(19));
    assert_eq!(fixture.tracked(), shape.members(&[sole, shared]));

    let mut releases = [
        (sole, &sole_owner, &retry),
        (shared, &shared_owner, &final_release),
    ];

    if !retry_first {
        releases.reverse();
    }

    let mut expected = vec![
        subscribe_json(shape, &[sole], &sole_owner),
        subscribe_json(shape, &[shared], &shared_owner),
    ];
    assert_eq!(fixture.recorded(), expected);

    for (index, (id, owner, release)) in releases.into_iter().enumerate() {
        fixture.unsubscribe(shape, &[id], release);
        expected.push(unsubscribe_json(shape, &[id], &owner.released_by(release)));

        let remaining: Vec<_> = releases[index + 1..].iter().map(|(id, _, _)| *id).collect();
        assert_eq!(fixture.tracked(), shape.members(&remaining));
        assert_eq!(fixture.recorded(), expected);
    }
}

#[rstest]
fn test_partial_subscribe_retries_missing_members(
    #[values(
        Instrument,
        BookDeltas,
        BookDepth,
        Quotes,
        Trades,
        Bars,
        MarkPrices,
        IndexPrices,
        FundingRates,
        InstrumentStatus,
        InstrumentClose,
        OptionGreeks
    )]
    shape: SubscriptionShape,
) {
    let (first, second) = (first_id(), second_id());

    let mut fixture = AdapterFixture::with_client(|client| {
        client.with_subscribe_failure(shape.partial_failure([first, first, foreign_id()]))
    });

    let acquisition = CommandFields::acquisition(11, 37);
    let release = CommandFields::release(13);

    fixture.subscribe(shape, &[second, first], &acquisition);
    assert_eq!(fixture.tracked(), shape.members(&[first]));

    fixture.subscribe(shape, &[second, first], &acquisition);
    assert_eq!(fixture.tracked(), shape.members(&[first, second]));

    // Both members share one acquisition, so they release together
    fixture.unsubscribe(shape, &[second, first], &release);
    assert_eq!(fixture.tracked(), shape.members(&[]));
    assert_eq!(
        fixture.recorded(),
        vec![
            subscribe_json(shape, &[second, first], &acquisition),
            subscribe_json(shape, &[second], &acquisition),
            unsubscribe_json(shape, &[second, first], &acquisition.released_by(&release)),
        ]
    );
}

#[rstest]
fn test_partial_release_retries_unreleased_members(
    #[values(
        Instrument,
        BookDeltas,
        BookDepth,
        Quotes,
        Trades,
        Bars,
        MarkPrices,
        IndexPrices,
        FundingRates,
        InstrumentStatus,
        InstrumentClose,
        OptionGreeks
    )]
    shape: SubscriptionShape,
) {
    let (first, second) = (first_id(), second_id());

    let mut fixture = AdapterFixture::with_client(|client| {
        client.with_unsubscribe_failure(shape.partial_failure([first, first, foreign_id()]))
    });

    let acquisition = CommandFields::acquisition(11, 37);
    let release = CommandFields::release(13);
    let retry = CommandFields::release(17);

    fixture.subscribe(shape, &[second, first], &acquisition);
    fixture.unsubscribe(shape, &[second, first], &release);
    assert_eq!(fixture.tracked(), shape.members(&[second]));

    fixture.unsubscribe(shape, &[second], &retry);
    assert_eq!(fixture.tracked(), shape.members(&[]));
    assert_eq!(
        fixture.recorded(),
        vec![
            subscribe_json(shape, &[second, first], &acquisition),
            unsubscribe_json(shape, &[second, first], &acquisition.released_by(&release)),
            unsubscribe_json(shape, &[second], &acquisition.released_by(&retry)),
        ]
    );
}

#[rstest]
fn test_partial_release_keeps_reported_member_owned_by_peer(
    #[values(
        Instrument,
        BookDeltas,
        BookDepth,
        Quotes,
        Trades,
        Bars,
        MarkPrices,
        IndexPrices,
        FundingRates,
        InstrumentStatus,
        InstrumentClose,
        OptionGreeks
    )]
    shape: SubscriptionShape,
) {
    let (first, second) = (first_id(), second_id());

    // The client reports the peer's member as released although the adapter never sent it
    let mut fixture = AdapterFixture::with_client(|client| {
        client.with_unsubscribe_failure(shape.partial_failure([first, first, foreign_id()]))
    });

    let owner = CommandFields::acquisition(11, 37);
    let release = CommandFields::release(17);
    let retry = CommandFields::release(19);
    let peer_release = CommandFields::release(23);

    fixture.subscribe(shape, &[first, second], &owner);
    fixture.subscribe(shape, &[first], &CommandFields::acquisition(13, 59));
    fixture.unsubscribe(shape, &[first, second], &release);
    assert_eq!(fixture.tracked(), shape.members(&[first, second]));

    fixture.unsubscribe(shape, &[second], &retry);
    assert_eq!(fixture.tracked(), shape.members(&[first]));

    fixture.unsubscribe(shape, &[first], &peer_release);
    assert_eq!(fixture.tracked(), shape.members(&[]));
    assert_eq!(
        fixture.recorded(),
        vec![
            subscribe_json(shape, &[first, second], &owner),
            unsubscribe_json(shape, &[second], &owner.released_by(&release)),
            unsubscribe_json(shape, &[second], &owner.released_by(&retry)),
            unsubscribe_json(shape, &[first], &owner.released_by(&peer_release)),
        ]
    );
}

#[rstest]
fn test_batch_without_single_route_is_rejected(
    #[values(
        Instrument,
        BookDeltas,
        BookDepth,
        Quotes,
        Trades,
        Bars,
        MarkPrices,
        IndexPrices,
        FundingRates,
        InstrumentStatus,
        InstrumentClose,
        OptionGreeks
    )]
    shape: SubscriptionShape,
) {
    let mut fixture = AdapterFixture::new();
    let ids = [first_id(), InstrumentId::from("AUD/USD.OTHER")];
    let acquisition = CommandFields::acquisition(13, 37);
    let release = CommandFields::release(19);

    // The members span venues, so only an explicit client ID gives them one route
    let unroutable = |ts_init| CommandFields {
        client_id: None,
        ..CommandFields::acquisition(ts_init, 59)
    };

    fixture.subscribe(shape, &ids, &unroutable(11));
    assert_eq!(fixture.tracked(), shape.members(&[]));
    assert!(fixture.recorded().is_empty());

    fixture.subscribe(shape, &ids, &acquisition);
    fixture.unsubscribe(shape, &ids, &unroutable(17));
    assert_eq!(fixture.tracked(), shape.members(&ids));

    fixture.unsubscribe(shape, &ids, &release);
    assert_eq!(fixture.tracked(), shape.members(&[]));
    assert_eq!(
        fixture.recorded(),
        vec![
            subscribe_json(shape, &ids, &acquisition),
            unsubscribe_json(shape, &ids, &acquisition.released_by(&release)),
        ]
    );
}

fn foreign_id() -> InstrumentId {
    InstrumentId::from("FOREIGN.SIM")
}
