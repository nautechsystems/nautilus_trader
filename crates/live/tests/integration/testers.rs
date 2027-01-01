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

use std::{cell::RefCell, rc::Rc, sync::Mutex};

use log::{Level, LevelFilter, Log, Metadata, Record};
use nautilus_common::{
    actor::{DataActor, DataActorNative},
    cache::Cache,
    clock::VirtualClock,
    messages::data::{DataCommand, RequestCommand},
    msgbus::{self, MessagingSwitchboard, stubs::get_typed_into_message_saving_handler},
};
use nautilus_model::identifiers::{InstrumentId, TraderId};
use nautilus_testkit::testers::{DataTester, DataTesterConfig};
use rstest::rstest;

mod dst {
    use super::*;

    #[rstest]
    fn test_data_tester_logs_rejected_requests() {
        // Native logging tests use nextest's per-test process isolation.
        struct DataTesterErrors(Mutex<Vec<String>>);

        impl Log for DataTesterErrors {
            fn enabled(&self, metadata: &Metadata<'_>) -> bool {
                metadata.level() == Level::Error
                    && metadata.target() == "nautilus_testkit::testers::data::actor"
            }

            fn log(&self, record: &Record<'_>) {
                if self.enabled(record.metadata()) {
                    self.0.lock().unwrap().push(record.args().to_string());
                }
            }

            fn flush(&self) {}
        }

        static ERRORS: DataTesterErrors = DataTesterErrors(Mutex::new(Vec::new()));
        log::set_logger(&ERRORS).unwrap();
        log::set_max_level(LevelFilter::Error);

        let (handler, saver) = get_typed_into_message_saving_handler::<DataCommand>(None);
        msgbus::register_data_command_endpoint(
            MessagingSwitchboard::data_engine_queue_execute(),
            handler,
        );

        // Equal seeds repeat the request IDs, which the message bus rejects as duplicates
        for _ in 0..2 {
            let runtime =
                madsim::runtime::Runtime::with_seed_and_config(7, madsim::Config::default());
            runtime.block_on(async {
                let config = DataTesterConfig::builder()
                    .instrument_ids(vec![InstrumentId::from("BTC-USDT.TEST")])
                    .request_instruments(true)
                    .request_book_snapshot(true)
                    .build()
                    .unwrap();
                let mut tester = DataTester::new(config);
                tester
                    .core_mut()
                    .register(
                        TraderId::from("TESTER-001"),
                        Rc::new(RefCell::new(VirtualClock::new())),
                        Rc::new(RefCell::new(Cache::default())),
                    )
                    .unwrap();

                tester.on_start().unwrap();
            });
        }

        let expected: Vec<_> = saver
            .get_messages()
            .into_iter()
            .map(|command| {
                let (request, request_id) = match command {
                    DataCommand::Request(RequestCommand::Instruments(request)) => {
                        ("instruments for TEST", request.request_id)
                    }
                    DataCommand::Request(RequestCommand::BookSnapshot(request)) => {
                        ("book snapshot for BTC-USDT.TEST", request.request_id)
                    }
                    other => panic!("Unexpected data command: {other:?}"),
                };

                format!(
                    "Failed to request {request}: Correlation ID <{request_id}> already has a registered handler"
                )
            })
            .collect();

        assert_eq!(expected.len(), 2);
        assert_eq!(*ERRORS.0.lock().unwrap(), expected);
    }
}
