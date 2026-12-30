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

use nautilus_common::messages::data::SubscribeCommand;
use rstest::rstest;

use super::{
    AdapterFixture, CommandFields,
    SubscriptionShape::{
        self, Bars, BookDeltas, BookDepth, Data, FundingRates, IndexPrices, Instrument,
        InstrumentClose, InstrumentStatus, Instruments, MarkPrices, OptionGreeks, Quotes, Trades,
    },
    first_id, subscribe_json, unsubscribe_json,
};
use crate::common::mocks::MockSubscribeFailure;

#[rstest]
fn test_replayed_subscribe_is_released_once(
    #[values(
        Data,
        Instrument,
        Instruments,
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
    let ids = [first_id()];
    let acquisition = CommandFields::acquisition(11, 37);
    let release = CommandFields::release(13);

    fixture.subscribe(shape, &ids, &acquisition);
    fixture.subscribe(shape, &ids, &acquisition);
    assert_eq!(fixture.tracked(), shape.members(&ids));

    fixture.unsubscribe(shape, &ids, &release);
    assert_eq!(fixture.tracked(), shape.members(&[]));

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

#[rstest]
fn test_untracked_unsubscribe_is_noop(
    #[values(
        Data,
        Instrument,
        Instruments,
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

    fixture.unsubscribe(shape, &[first_id()], &CommandFields::release(11));

    assert_eq!(fixture.tracked(), shape.members(&[]));
    assert!(fixture.recorded().is_empty());
}

#[rstest]
fn test_shared_subscription_is_released_by_final_owner(
    #[values(
        Data,
        Instrument,
        Instruments,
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
    let ids = [first_id()];
    let first_owner = CommandFields::acquisition(11, 37);
    let second_owner = CommandFields::acquisition(13, 59);
    let final_release = CommandFields::release(19);

    fixture.subscribe(shape, &ids, &first_owner);
    fixture.subscribe(shape, &ids, &second_owner);
    fixture.unsubscribe(shape, &ids, &CommandFields::release(17));
    assert_eq!(fixture.tracked(), shape.members(&ids));
    assert_eq!(
        fixture.recorded(),
        vec![subscribe_json(shape, &ids, &first_owner)]
    );

    fixture.unsubscribe(shape, &ids, &final_release);
    assert_eq!(fixture.tracked(), shape.members(&[]));
    assert_eq!(
        fixture.recorded(),
        vec![
            subscribe_json(shape, &ids, &first_owner),
            unsubscribe_json(shape, &ids, &first_owner.released_by(&final_release)),
        ]
    );
}

#[rstest]
fn test_failed_subscribe_retains_no_owner(
    #[values(
        Data,
        Instrument,
        Instruments,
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
        client.with_subscribe_failure(MockSubscribeFailure::Any)
    });

    let ids = [first_id()];
    let retry = CommandFields::acquisition(13, 59);
    let release = CommandFields::release(17);

    fixture.subscribe(shape, &ids, &CommandFields::acquisition(11, 37));
    assert_eq!(fixture.tracked(), shape.members(&[]));
    assert!(fixture.recorded().is_empty());

    fixture.subscribe(shape, &ids, &retry);
    assert_eq!(fixture.tracked(), shape.members(&ids));

    // One release is enough only if the failed attempt retained no owner
    fixture.unsubscribe(shape, &ids, &release);
    assert_eq!(fixture.tracked(), shape.members(&[]));
    assert_eq!(
        fixture.recorded(),
        vec![
            subscribe_json(shape, &ids, &retry),
            unsubscribe_json(shape, &ids, &retry.released_by(&release)),
        ]
    );
}

#[rstest]
fn test_failed_unsubscribe_retries_original_route(
    #[values(
        Data,
        Instrument,
        Instruments,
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
    #[values(false, true)] reacquire: bool,
) {
    let mut fixture = AdapterFixture::with_client(|client| {
        client.with_unsubscribe_failure(MockSubscribeFailure::Any)
    });

    let ids = [first_id()];
    let acquisition = CommandFields::acquisition(11, 37);
    let retry = CommandFields::release(19);

    fixture.subscribe(shape, &ids, &acquisition);
    fixture.unsubscribe(shape, &ids, &CommandFields::release(13));

    if reacquire {
        fixture.subscribe(shape, &ids, &CommandFields::acquisition(17, 59));
    }

    assert_eq!(fixture.tracked(), shape.members(&ids));
    assert_eq!(
        fixture.recorded(),
        vec![subscribe_json(shape, &ids, &acquisition)]
    );

    fixture.unsubscribe(shape, &ids, &retry);
    assert_eq!(fixture.tracked(), shape.members(&[]));
    assert_eq!(
        fixture.recorded(),
        vec![
            subscribe_json(shape, &ids, &acquisition),
            unsubscribe_json(shape, &ids, &acquisition.released_by(&retry)),
        ]
    );
}

#[rstest]
fn test_direct_custom_data_subscribe_dispatches_once() {
    let mut fixture = AdapterFixture::new();
    let ids = [first_id()];
    let acquisition = CommandFields::acquisition(11, 37);
    for _ in 0..2 {
        let SubscribeCommand::Data(command) = Data.subscribe(&ids, &acquisition) else {
            unreachable!()
        };

        fixture.adapter.subscribe(command).unwrap();
    }

    assert_eq!(fixture.tracked(), Data.members(&ids));
    assert_eq!(
        fixture.recorded(),
        vec![subscribe_json(Data, &ids, &acquisition)]
    );
}
