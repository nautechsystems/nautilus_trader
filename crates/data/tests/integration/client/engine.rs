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

use std::{cell::RefCell, rc::Rc};

use nautilus_common::{cache::Cache, clock::VirtualClock, messages::data::DataCommand};
use nautilus_core::Params;
use nautilus_data::{client::DataClientAdapter, engine::DataEngine};
use rstest::rstest;
use serde_json::json;

use super::{
    AdapterFixture, CommandFields,
    SubscriptionShape::{
        self, Bars, BookDeltas, BookDepth, Data, FundingRates, IndexPrices, Instrument,
        InstrumentClose, InstrumentStatus, Instruments, MarkPrices, OptionGreeks, Quotes, Trades,
    },
    client_id, first_id, recorded_commands, subscribe_json, tracked_members, unsubscribe_json,
};
use crate::common::mocks::MockSubscribeFailure;

#[rstest]
fn test_engine_reset_clears_tracking_and_ownership(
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
    let fixture = AdapterFixture::new();
    let commands = Rc::clone(&fixture.commands);
    let mut engine = engine_with(fixture.adapter);
    let ids = [first_id()];
    let before = CommandFields::acquisition(11, 37);
    let after = CommandFields::acquisition(13, 59);
    let release = CommandFields::release(17);

    client(&mut engine).execute_subscribe(shape.subscribe(&ids, &before));
    engine.reset();
    assert_eq!(tracked_members(client(&mut engine)), shape.members(&[]));

    client(&mut engine).execute_subscribe(shape.subscribe(&ids, &after));
    assert_eq!(tracked_members(client(&mut engine)), shape.members(&ids));

    // One release is enough only if the reset also cleared the earlier owner
    client(&mut engine).execute_unsubscribe(&shape.unsubscribe(&ids, &release));
    assert_eq!(tracked_members(client(&mut engine)), shape.members(&[]));
    assert_eq!(
        recorded_commands(&commands),
        vec![
            subscribe_json(shape, &ids, &before),
            subscribe_json(shape, &ids, &after),
            unsubscribe_json(shape, &ids, &after.released_by(&release)),
        ]
    );
}

#[rstest]
fn test_engine_release_follows_accepted_route_after_failed_subscribe(
    #[values(
        Data,
        Instrument,
        Instruments,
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
    let fixture = AdapterFixture::with_client(|client| {
        client.with_subscribe_failure(MockSubscribeFailure::Any)
    });

    let commands = Rc::clone(&fixture.commands);
    let mut engine = engine_with(fixture.adapter);
    let ids = [first_id()];
    let final_release = CommandFields::acquisition(19, 0);

    // An explicit start keeps the streaming feature from adding one to the client command
    let accepted = CommandFields {
        params: Some(Params::new(
            [
                ("route".to_string(), json!(59)),
                ("start_ns".to_string(), json!(7)),
            ]
            .into(),
        )),
        ..CommandFields::acquisition(13, 59)
    };

    for owner in [&CommandFields::acquisition(11, 37), &accepted] {
        engine.execute(DataCommand::Subscribe(shape.subscribe(&ids, owner)));
    }

    assert_eq!(tracked_members(client(&mut engine)), shape.members(&ids));

    // The engine keeps the failed owner's intent, so the feed outlives the first release
    for release in [&CommandFields::acquisition(17, 0), &final_release] {
        assert_eq!(
            recorded_commands(&commands),
            vec![subscribe_json(shape, &ids, &accepted)]
        );
        engine.execute(DataCommand::Unsubscribe(shape.unsubscribe(&ids, release)));
    }

    assert_eq!(tracked_members(client(&mut engine)), shape.members(&[]));
    assert_eq!(
        recorded_commands(&commands),
        vec![
            subscribe_json(shape, &ids, &accepted),
            unsubscribe_json(shape, &ids, &accepted.released_by(&final_release)),
        ]
    );
}

fn engine_with(adapter: DataClientAdapter) -> DataEngine {
    let mut engine = DataEngine::new(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::new(RefCell::new(Cache::default())),
        None,
    );

    engine.register_client(adapter, None);
    engine
}

fn client(engine: &mut DataEngine) -> &mut DataClientAdapter {
    engine.get_client(Some(&client_id()), None).unwrap()
}
