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

use indexmap::IndexMap;
use nautilus_model::enums::BarIntervalType;

use super::{
    spread::{generic_futures_spread, generic_futures_spread_legs},
    *,
};

#[rstest]
#[case::default_alignment(0)]
#[case::origin_offset(250_000_000)]
fn test_continuous_future_time_bars_preserve_boundary_ticks_across_segments(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    #[case] offset_ns: u64,
) {
    let _ = stub_msgbus;
    let clock = data_engine_clock_at(14_000_000_000);
    let cache = Rc::new(RefCell::new(Cache::default()));
    let pre_id = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let post_id = add_es_contract(&cache, "ESM24.GLBX", "ESM24");
    let mut engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let recorder = Rc::new(RefCell::new(Vec::new()));
    let client_clock = Rc::new(RefCell::new(VirtualClock::new()));
    register_mock_client(
        client_clock,
        Rc::clone(&cache),
        client_id,
        Venue::from("GLBX"),
        None,
        &recorder,
        &mut engine,
    );
    let bar_type = BarType::from("ES.GLBX-1-SECOND-LAST-INTERNAL");
    let parent_id = UUID4::new();
    let mut params = json!({
        "continuous_future_adjustment_mode": "BACKWARD_SPREAD",
        "continuous_future_transitions": [{
            "transition_time_ns": 11_500_000_000_u64 + offset_ns,
            "pre_instrument_id": pre_id.to_string(),
            "post_instrument_id": post_id.to_string(),
            "pre_price": "100.00",
            "post_price": "95.00"
        }]
    });

    if offset_ns != 0 {
        params["origin_offset"] = json!(offset_ns);
    }
    let params = params_from_json(params);
    let (handler, saver) = get_response_saving_handler::<BarsResponse>(None);
    msgbus::register_response_handler(&parent_id, handler);

    let request = RequestBars::new(
        bar_type,
        Some(UnixNanos::from(10_500_000_000 + offset_ns).to_datetime_utc()),
        Some(UnixNanos::from(12_000_000_000 + offset_ns).to_datetime_utc()),
        None,
        Some(client_id),
        parent_id,
        UnixNanos::from(14_000_000_000),
        Some(params),
    );
    engine
        .execute_request(RequestCommand::Bars(request))
        .unwrap();
    let child = recorded_trades_request(&recorder, 0);
    let trades = vec![
        make_trade(pre_id, "100.00", 2, "pre-open", 10_500_000_000 + offset_ns),
        make_trade(pre_id, "101.00", 3, "pre-close", 11_000_000_000 + offset_ns),
    ];
    engine.response(DataResponse::Trades(TradesResponse::new(
        child.request_id,
        client_id,
        pre_id,
        trades,
        None,
        None,
        UnixNanos::from(11_000_000_000 + offset_ns),
        child.params,
    )));
    assert_eq!(cache.borrow().bars(&bar_type), None);
    assert_eq!(saver.get_messages().len(), 0);

    let first = Bar::new(
        bar_type,
        Price::from("95.00"),
        Price::from("96.00"),
        Price::from("95.00"),
        Price::from("96.00"),
        Quantity::from(5),
        UnixNanos::from(11_000_000_000 + offset_ns),
        UnixNanos::from(11_000_000_000 + offset_ns),
    );
    let child = recorded_trades_request(&recorder, 1);
    let trade = make_trade(
        post_id,
        "98.00",
        5,
        "post-first",
        12_000_000_000 + offset_ns,
    );
    engine.response_envelope(DataResponseEnvelope::new(
        DataResponse::Trades(TradesResponse::new(
            child.request_id,
            client_id,
            post_id,
            vec![trade],
            None,
            None,
            UnixNanos::from(12_000_000_000 + offset_ns),
            child.params.clone(),
        )),
        false,
        None,
    ));
    assert_eq!(cache.borrow().bars(&bar_type), Some(vec![first]));
    assert_eq!(saver.get_messages().len(), 0);

    let trade = make_trade(post_id, "99.00", 7, "post-last", 12_000_000_000 + offset_ns);
    engine.response(DataResponse::Trades(TradesResponse::new(
        child.request_id,
        client_id,
        post_id,
        vec![trade],
        None,
        None,
        UnixNanos::from(12_000_000_000 + offset_ns),
        child.params,
    )));

    let last = Bar::new(
        bar_type,
        Price::from("98.00"),
        Price::from("99.00"),
        Price::from("98.00"),
        Price::from("99.00"),
        Quantity::from(12),
        UnixNanos::from(12_000_000_000 + offset_ns),
        UnixNanos::from(12_000_000_000 + offset_ns),
    );
    let responses = saver.get_messages();
    assert_eq!(cache.borrow().bars(&bar_type), Some(vec![last, first]));
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].correlation_id, parent_id);
    assert_eq!(response_data_count(&responses[0]), Some(4));
}

#[rstest]
#[case("LAST")]
#[case("MARK")]
#[case("INDEX")]
fn test_continuous_future_request_adjusts_external_bars_across_transitions(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    #[case] price_type: &str,
) {
    let _ = stub_msgbus;
    let minute = |value: u64| value * 60_000_000_000;
    let clock = data_engine_clock_at(minute(3));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let esh = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let esm = add_es_contract(&cache, "ESM24.GLBX", "ESM24");
    let esu = add_es_contract(&cache, "ESU24.GLBX", "ESU24");

    let venue = Venue::from("GLBX");
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let target_bar_type =
        BarType::from(format!("ES.GLBX-1-MINUTE-{price_type}-INTERNAL@1-MINUTE-EXTERNAL").as_str());
    let parent_id = UUID4::new();
    let params = params_from_json(json!({
        "continuous_future_adjustment_mode": "BACKWARD_SPREAD",
        "continuous_future_transitions": [
            {
                "transition_time_ns": minute(1),
                "pre_instrument_id": esh.to_string(),
                "post_instrument_id": esm.to_string(),
                "pre_price": "100.00",
                "post_price": "95.00"
            },
            {
                "transition_time_ns": minute(2),
                "pre_instrument_id": esm.to_string(),
                "post_instrument_id": esu.to_string(),
                "pre_price": "110.00",
                "post_price": "105.00"
            }
        ]
    }));
    let (response_handler, response_saver) =
        get_response_saving_handler::<BarsResponse>(Some(Ustr::from("continuous-external-bars")));
    msgbus::register_response_handler(&parent_id, response_handler);

    let request = RequestBars::new(
        target_bar_type,
        Some(UnixNanos::from(minute(1)).to_datetime_utc()),
        Some(UnixNanos::from(minute(3)).to_datetime_utc()),
        None,
        Some(client_id),
        parent_id,
        UnixNanos::default(),
        Some(params),
    );
    data_engine
        .execute_request(RequestCommand::Bars(request))
        .unwrap();

    let child = recorded_bars_request(&recorder, 0);
    let parent_id_str = parent_id.to_string();
    assert_eq!(
        child.single_bar_type().unwrap(),
        BarType::from(format!("ESH24.GLBX-1-MINUTE-{price_type}-EXTERNAL").as_str())
    );
    assert_eq!(
        child
            .params
            .as_ref()
            .and_then(|params| params.get_str("continuous_future_parent_request_id")),
        Some(parent_id_str.as_str()),
    );
    data_engine.response(DataResponse::Bars(BarsResponse::new(
        child.request_id,
        client_id,
        child.single_bar_type().unwrap(),
        vec![make_bar(
            child.single_bar_type().unwrap(),
            "100.00",
            "101.00",
            "99.00",
            "100.50",
            1,
            minute(1),
        )],
        None,
        None,
        UnixNanos::from(minute(1)),
        child.params,
    )));
    assert_eq!(
        cache
            .borrow()
            .bar(&target_bar_type.standard())
            .map(|bar| bar.open),
        Some(Price::from("90.00"))
    );

    let child = recorded_bars_request(&recorder, 1);
    assert_eq!(
        child.single_bar_type().unwrap(),
        BarType::from(format!("ESM24.GLBX-1-MINUTE-{price_type}-EXTERNAL").as_str())
    );
    data_engine.response(DataResponse::Bars(BarsResponse::new(
        child.request_id,
        client_id,
        child.single_bar_type().unwrap(),
        vec![make_bar(
            child.single_bar_type().unwrap(),
            "96.00",
            "97.00",
            "95.50",
            "96.50",
            2,
            minute(2),
        )],
        None,
        None,
        UnixNanos::from(minute(2)),
        child.params,
    )));
    assert_eq!(
        cache
            .borrow()
            .bar(&target_bar_type.standard())
            .map(|bar| bar.open),
        Some(Price::from("91.00"))
    );

    let child = recorded_bars_request(&recorder, 2);
    assert_eq!(
        child.single_bar_type().unwrap(),
        BarType::from(format!("ESU24.GLBX-1-MINUTE-{price_type}-EXTERNAL").as_str())
    );
    data_engine.response(DataResponse::Bars(BarsResponse::new(
        child.request_id,
        client_id,
        child.single_bar_type().unwrap(),
        vec![make_bar(
            child.single_bar_type().unwrap(),
            "106.00",
            "107.00",
            "105.50",
            "106.50",
            3,
            minute(3),
        )],
        None,
        None,
        UnixNanos::from(minute(3)),
        child.params,
    )));

    let cached_bar = cache
        .borrow()
        .bar(&target_bar_type.standard())
        .copied()
        .unwrap();
    assert_eq!(cached_bar.open, Price::from("106.00"));
    assert_eq!(cached_bar.high, Price::from("107.00"));
    assert_eq!(cached_bar.low, Price::from("105.50"));
    assert_eq!(cached_bar.close, Price::from("106.50"));
    assert_eq!(cached_bar.volume, Quantity::from(3));
    let responses = response_saver.get_messages();
    assert_eq!(responses.len(), 1);
    assert_eq!(response_data_count(&responses[0]), Some(3));
}

#[rstest]
#[case::wrong_bar_type_in_header("INDEX", "LAST", true, true)]
#[case::wrong_bar_type_in_row("INDEX", "LAST", false, true)]
#[case::wrong_bar_type_in_partial_row("INDEX", "LAST", false, false)]
#[case::index_row_in_last_response("LAST", "INDEX", false, true)]
fn test_continuous_future_rejects_mismatched_bar_response(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    #[case] price_type: &str,
    #[case] wrong_price_type: &str,
    #[case] wrong_header: bool,
    #[case] completed: bool,
) {
    let minute = 60_000_000_000;
    let cache = Rc::new(RefCell::new(Cache::default()));
    let esh = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let esm = add_es_contract(&cache, "ESM24.GLBX", "ESM24");
    let mut engine = DataEngine::new(data_engine_clock_at(2 * minute), Rc::clone(&cache), None);
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        client_id,
        Venue::from("GLBX"),
        None,
        &recorder,
        &mut engine,
    );

    let parent_id = UUID4::new();
    let target =
        BarType::from(format!("ES.GLBX-1-MINUTE-{price_type}-INTERNAL@1-MINUTE-EXTERNAL").as_str());
    let params = params_from_json(json!({
        "continuous_future_adjustment_mode": "BACKWARD_SPREAD",
        "continuous_future_transitions": [{
            "transition_time_ns": 2 * minute,
            "pre_instrument_id": esh.to_string(),
            "post_instrument_id": esm.to_string(),
            "pre_price": "100.00",
            "post_price": "95.00"
        }]
    }));
    let (handler, saver) = get_typed_message_saving_handler::<DataResponseEnvelope>(None);
    msgbus::register_response_handler(&parent_id, handler);
    engine
        .execute_request(RequestCommand::Bars(RequestBars::new(
            target,
            Some(UnixNanos::from(minute).to_datetime_utc()),
            Some(UnixNanos::from(2 * minute).to_datetime_utc()),
            None,
            Some(client_id),
            parent_id,
            UnixNanos::default(),
            Some(params),
        )))
        .unwrap();

    let child = recorded_bars_request(&recorder, 0);
    let expected = BarType::from(format!("ESH24.GLBX-1-MINUTE-{price_type}-EXTERNAL").as_str());
    let wrong = BarType::from(format!("ESH24.GLBX-1-MINUTE-{wrong_price_type}-EXTERNAL").as_str());
    assert_eq!(child.single_bar_type().unwrap(), expected);

    let (header, row_type) = if wrong_header {
        (wrong, expected)
    } else {
        (expected, wrong)
    };

    let reply = |header, row_type, completed| {
        DataResponseEnvelope::new(
            DataResponse::Bars(BarsResponse::new(
                child.request_id,
                client_id,
                header,
                vec![make_bar(
                    row_type, "100.00", "101.00", "99.00", "100.50", 0, minute,
                )],
                None,
                None,
                UnixNanos::from(minute),
                child.params.clone(),
            )),
            completed,
            None,
        )
    };

    engine.response_envelope(reply(header, row_type, completed));
    if !completed {
        engine.response_envelope(reply(expected, expected, false));
        engine.response_envelope(reply(expected, wrong, true));
    }

    assert_eq!(stub_msgbus.borrow().res_count(), 1);
    assert_eq!(recorder.borrow().len(), 1);
    let responses = saver.get_messages();
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].correlation_id(), &parent_id);
    assert!(responses[0].completed());
    assert!(responses[0].response().is_none());
    let reason = format!("Continuous future segment response must contain only {expected} bars");
    assert_eq!(responses[0].failure_reason(), Some(reason.as_str()));
    assert_eq!(cache.borrow().bar(&expected), None);
    assert_eq!(cache.borrow().bar(&wrong), None);
    assert_eq!(cache.borrow().bar(&target.standard()), None);
}

#[rstest]
fn test_continuous_future_request_ignores_time_range_generator_for_segments(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    // Each segment child requests its whole window, so the parent never advances on a partial
    // time-range window.
    let _ = stub_msgbus;
    let minute = |value: u64| value * 60_000_000_000;
    let clock = data_engine_clock_at(minute(3));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let esh = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let esm = add_es_contract(&cache, "ESM24.GLBX", "ESM24");

    let venue = Venue::from("GLBX");
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let params = params_from_json(json!({
        "time_range_generator": "",
        "durations_seconds": [10],
        "continuous_future_adjustment_mode": "BACKWARD_SPREAD",
        "continuous_future_transitions": [
            {
                "transition_time_ns": minute(2),
                "pre_instrument_id": esh.to_string(),
                "post_instrument_id": esm.to_string(),
                "pre_price": "100.00",
                "post_price": "95.00"
            }
        ]
    }));

    let request = RequestBars::new(
        BarType::from("ES.GLBX-1-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL"),
        Some(UnixNanos::from(minute(1)).to_datetime_utc()),
        Some(UnixNanos::from(minute(3)).to_datetime_utc()),
        None,
        Some(client_id),
        UUID4::new(),
        UnixNanos::default(),
        Some(params),
    );
    data_engine
        .execute_request(RequestCommand::Bars(request))
        .unwrap();

    let child = recorded_bars_request(&recorder, 0);
    assert_eq!(
        child.start.map(|dt| dt.as_nanosecond()),
        Some(i128::from(minute(1)))
    );
    assert_eq!(
        child.end.map(|dt| dt.as_nanosecond()),
        Some(i128::from(minute(2)))
    );
    assert!(
        child
            .params
            .as_ref()
            .is_some_and(|params| !params.contains_key("time_range_generator"))
    );
    assert_eq!(data_engine.time_range_pipeline_count(), 0);
}

#[rstest]
fn test_continuous_future_request_inserts_history_behind_newer_live_bar(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let minute = |value: u64| value * 60_000_000_000;
    let clock = data_engine_clock_at(minute(3));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let esh = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let esm = add_es_contract(&cache, "ESM24.GLBX", "ESM24");

    let venue = Venue::from("GLBX");
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let target_bar_type = BarType::from("ES.GLBX-1-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL");

    // a live bar is cached under the standard bar type before the requested history
    let standard = target_bar_type.standard();
    data_engine.process_data(Data::Bar(make_bar(
        standard,
        "108.00",
        "108.00",
        "108.00",
        "108.00",
        1,
        minute(3),
    )));
    assert_eq!(
        cache.borrow().bar(&standard).map(|bar| bar.ts_event),
        Some(UnixNanos::from(minute(3))),
    );

    let parent_id = UUID4::new();
    let params = params_from_json(json!({
        "continuous_future_adjustment_mode": "BACKWARD_SPREAD",
        "continuous_future_transitions": [
            {
                "transition_time_ns": minute(2),
                "pre_instrument_id": esh.to_string(),
                "post_instrument_id": esm.to_string(),
                "pre_price": "100.00",
                "post_price": "95.00"
            }
        ]
    }));

    let request = RequestBars::new(
        target_bar_type,
        Some(UnixNanos::from(minute(0)).to_datetime_utc()),
        Some(UnixNanos::from(minute(2)).to_datetime_utc()),
        None,
        Some(client_id),
        parent_id,
        UnixNanos::default(),
        Some(params),
    );
    data_engine
        .execute_request(RequestCommand::Bars(request))
        .unwrap();

    let child = recorded_bars_request(&recorder, 0);
    assert_eq!(
        child.single_bar_type().unwrap(),
        BarType::from("ESH24.GLBX-1-MINUTE-LAST-EXTERNAL")
    );
    data_engine.response(DataResponse::Bars(BarsResponse::new(
        child.request_id,
        client_id,
        child.single_bar_type().unwrap(),
        vec![
            make_bar(
                child.single_bar_type().unwrap(),
                "100.00",
                "100.00",
                "100.00",
                "100.00",
                1,
                minute(0),
            ),
            make_bar(
                child.single_bar_type().unwrap(),
                "101.00",
                "101.00",
                "101.00",
                "101.00",
                1,
                minute(1),
            ),
        ],
        None,
        None,
        UnixNanos::from(minute(1)),
        child.params,
    )));

    // the requested history is inserted behind the newer live bar
    let stamps: Vec<_> = cache
        .borrow()
        .bars(&standard)
        .map_or_default(|bars| bars.iter().map(|bar| bar.ts_event).collect());
    assert_eq!(
        stamps,
        vec![
            UnixNanos::from(minute(3)),
            UnixNanos::from(minute(1)),
            UnixNanos::from(minute(0)),
        ],
    );
}

#[rstest]
fn test_continuous_future_request_applies_ratio_to_external_bars(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let minute = |value: u64| value * 60_000_000_000;
    let clock = data_engine_clock_at(minute(2));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let esh = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let esm = add_es_contract(&cache, "ESM24.GLBX", "ESM24");

    let venue = Venue::from("GLBX");
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let target_bar_type = BarType::from("ES.GLBX-1-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL");
    let parent_id = UUID4::new();
    let params = params_from_json(json!({
        "continuous_future_adjustment_mode": "BACKWARD_RATIO",
        "continuous_future_transitions": [
            {
                "transition_time_ns": minute(1),
                "pre_instrument_id": esh.to_string(),
                "post_instrument_id": esm.to_string(),
                "pre_price": "100.00",
                "post_price": "50.00"
            }
        ]
    }));
    let (response_handler, response_saver) =
        get_response_saving_handler::<BarsResponse>(Some(Ustr::from("continuous-ratio-bars")));
    msgbus::register_response_handler(&parent_id, response_handler);

    let request = RequestBars::new(
        target_bar_type,
        Some(UnixNanos::from(minute(1)).to_datetime_utc()),
        Some(UnixNanos::from(minute(2)).to_datetime_utc()),
        None,
        Some(client_id),
        parent_id,
        UnixNanos::default(),
        Some(params),
    );
    data_engine
        .execute_request(RequestCommand::Bars(request))
        .unwrap();

    let child = recorded_bars_request(&recorder, 0);
    data_engine.response(DataResponse::Bars(BarsResponse::new(
        child.request_id,
        client_id,
        child.single_bar_type().unwrap(),
        vec![make_bar(
            child.single_bar_type().unwrap(),
            "100.00",
            "101.00",
            "99.00",
            "100.50",
            1,
            minute(1),
        )],
        None,
        None,
        UnixNanos::from(minute(1)),
        child.params,
    )));
    assert_eq!(
        cache
            .borrow()
            .bar(&target_bar_type.standard())
            .map(|bar| bar.open),
        Some(Price::from("50.00"))
    );

    let child = recorded_bars_request(&recorder, 1);
    data_engine.response(DataResponse::Bars(BarsResponse::new(
        child.request_id,
        client_id,
        child.single_bar_type().unwrap(),
        vec![make_bar(
            child.single_bar_type().unwrap(),
            "55.00",
            "56.00",
            "54.50",
            "55.50",
            2,
            minute(2),
        )],
        None,
        None,
        UnixNanos::from(minute(2)),
        child.params,
    )));

    let cached_bar = cache
        .borrow()
        .bar(&target_bar_type.standard())
        .copied()
        .unwrap();
    assert_eq!(cached_bar.open, Price::from("55.00"));
    assert_eq!(cached_bar.close, Price::from("55.50"));
    let responses = response_saver.get_messages();
    assert_eq!(responses.len(), 1);
    assert_eq!(response_data_count(&responses[0]), Some(2));
}

#[rstest]
fn test_continuous_future_request_preserves_bar_type_chain(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let clock = data_engine_clock_at(80);
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let esh = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let esm = add_es_contract(&cache, "ESM24.GLBX", "ESM24");

    let venue = Venue::from("GLBX");
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let bar_type_1 = BarType::from("ES.GLBX-2-TICK-LAST-INTERNAL@1-TICK-EXTERNAL");
    let bar_type_2 = BarType::from("ES.GLBX-4-TICK-LAST-INTERNAL@2-TICK-INTERNAL");
    let parent_id = UUID4::new();
    let params = params_from_json(json!({
        "bar_types": [bar_type_1.to_string(), bar_type_2.to_string()],
        "continuous_future_adjustment_mode": "BACKWARD_SPREAD",
        "continuous_future_transitions": [
            {
                "transition_time_ns": 50,
                "pre_instrument_id": esh.to_string(),
                "post_instrument_id": esm.to_string(),
                "pre_price": "103.00",
                "post_price": "95.00"
            }
        ]
    }));
    let (response_handler, response_saver) =
        get_response_saving_handler::<BarsResponse>(Some(Ustr::from("continuous-chain-bars")));
    msgbus::register_response_handler(&parent_id, response_handler);

    let request = RequestBars::new(
        bar_type_2,
        Some(UnixNanos::from(0).to_datetime_utc()),
        Some(UnixNanos::from(80).to_datetime_utc()),
        None,
        Some(client_id),
        parent_id,
        UnixNanos::default(),
        Some(params),
    );
    data_engine
        .execute_request(RequestCommand::Bars(request))
        .unwrap();

    let child = recorded_bars_request(&recorder, 0);
    assert_eq!(
        child.single_bar_type().unwrap(),
        BarType::from("ESH24.GLBX-1-TICK-LAST-EXTERNAL")
    );
    data_engine.response(DataResponse::Bars(BarsResponse::new(
        child.request_id,
        client_id,
        child.single_bar_type().unwrap(),
        vec![
            make_bar(
                child.single_bar_type().unwrap(),
                "100.00",
                "100.00",
                "100.00",
                "100.00",
                1,
                1,
            ),
            make_bar(
                child.single_bar_type().unwrap(),
                "101.00",
                "101.00",
                "101.00",
                "101.00",
                1,
                2,
            ),
            make_bar(
                child.single_bar_type().unwrap(),
                "102.00",
                "102.00",
                "102.00",
                "102.00",
                1,
                3,
            ),
            make_bar(
                child.single_bar_type().unwrap(),
                "103.00",
                "103.00",
                "103.00",
                "103.00",
                1,
                4,
            ),
        ],
        None,
        None,
        UnixNanos::from(4),
        child.params,
    )));

    let child = recorded_bars_request(&recorder, 1);
    assert_eq!(
        child.single_bar_type().unwrap(),
        BarType::from("ESM24.GLBX-1-TICK-LAST-EXTERNAL")
    );
    data_engine.response(DataResponse::Bars(BarsResponse::new(
        child.request_id,
        client_id,
        child.single_bar_type().unwrap(),
        vec![
            make_bar(
                child.single_bar_type().unwrap(),
                "95.00",
                "95.00",
                "95.00",
                "95.00",
                1,
                51,
            ),
            make_bar(
                child.single_bar_type().unwrap(),
                "96.00",
                "96.00",
                "96.00",
                "96.00",
                1,
                52,
            ),
            make_bar(
                child.single_bar_type().unwrap(),
                "97.00",
                "97.00",
                "97.00",
                "97.00",
                1,
                53,
            ),
            make_bar(
                child.single_bar_type().unwrap(),
                "98.00",
                "98.00",
                "98.00",
                "98.00",
                1,
                54,
            ),
        ],
        None,
        None,
        UnixNanos::from(54),
        child.params,
    )));

    // Aggregated bars are cached under the standard bar type (v1 parity)
    let first_level = cache.borrow().bar(&bar_type_1.standard()).copied().unwrap();
    assert_eq!(first_level.open, Price::from("97.00"));
    assert_eq!(first_level.close, Price::from("98.00"));
    assert_eq!(first_level.volume, Quantity::from(2));
    let second_level = cache.borrow().bar(&bar_type_2.standard()).copied().unwrap();
    assert_eq!(second_level.open, Price::from("92.00"));
    assert_eq!(second_level.high, Price::from("98.00"));
    assert_eq!(second_level.low, Price::from("92.00"));
    assert_eq!(second_level.close, Price::from("98.00"));
    assert_eq!(second_level.volume, Quantity::from(8));
    let responses = response_saver.get_messages();
    assert_eq!(responses.len(), 1);
    assert_eq!(response_data_count(&responses[0]), Some(8));
}

#[rstest]
#[case::request_type(false)]
#[case::bar_types_override(true)]
fn test_continuous_future_request_uses_quote_tick_source(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    #[case] override_request_type: bool,
) {
    let _ = stub_msgbus;
    let clock = data_engine_clock_at(20);
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let esh = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let esm = add_es_contract(&cache, "ESM24.GLBX", "ESM24");

    let venue = Venue::from("GLBX");
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let target_bar_type = BarType::from("ES.GLBX-2-TICK-BID-INTERNAL");
    let parent_id = UUID4::new();
    let mut params = json!({
        "continuous_future_adjustment_mode": "BACKWARD_SPREAD",
        "continuous_future_transitions": [
            {
                "transition_time_ns": 10,
                "pre_instrument_id": esh.to_string(),
                "post_instrument_id": esm.to_string(),
                "pre_price": "100.00",
                "post_price": "110.00"
            }
        ]
    });

    let request_bar_type = if override_request_type {
        params["bar_types"] = json!([target_bar_type.to_string()]);
        BarType::from("ES.GLBX-2-TICK-LAST-INTERNAL")
    } else {
        target_bar_type
    };

    let params = params_from_json(params);
    let (response_handler, response_saver) =
        get_response_saving_handler::<BarsResponse>(Some(Ustr::from("continuous-quote-bars")));
    msgbus::register_response_handler(&parent_id, response_handler);

    let request = RequestBars::new(
        request_bar_type,
        Some(UnixNanos::from(0).to_datetime_utc()),
        Some(UnixNanos::from(20).to_datetime_utc()),
        None,
        Some(client_id),
        parent_id,
        UnixNanos::default(),
        Some(params),
    );
    data_engine
        .execute_request(RequestCommand::Bars(request))
        .unwrap();

    let child = recorded_quotes_request(&recorder, 0);
    let parent_id_str = parent_id.to_string();
    assert_eq!(child.single_instrument_id().unwrap(), esh);
    assert_eq!(
        child
            .params
            .as_ref()
            .and_then(|params| params.get_str("continuous_future_parent_request_id")),
        Some(parent_id_str.as_str()),
    );
    data_engine.response(DataResponse::Quotes(QuotesResponse::new(
        child.request_id,
        client_id,
        child.single_instrument_id().unwrap(),
        vec![make_quote(
            child.single_instrument_id().unwrap(),
            "100.00",
            "100.25",
            1,
        )],
        None,
        None,
        UnixNanos::from(1),
        child.params,
    )));

    let child = recorded_quotes_request(&recorder, 1);
    assert_eq!(child.single_instrument_id().unwrap(), esm);
    data_engine.response(DataResponse::Quotes(QuotesResponse::new(
        child.request_id,
        client_id,
        child.single_instrument_id().unwrap(),
        vec![make_quote(
            child.single_instrument_id().unwrap(),
            "111.00",
            "111.25",
            11,
        )],
        None,
        None,
        UnixNanos::from(11),
        child.params,
    )));

    let cached_bar = cache.borrow().bar(&target_bar_type).copied().unwrap();
    assert_eq!(cached_bar.open, Price::from("110.00"));
    assert_eq!(cached_bar.close, Price::from("111.00"));
    assert_eq!(cached_bar.volume, Quantity::from(2));
    let responses = response_saver.get_messages();
    assert_eq!(responses.len(), 1);
    assert_eq!(response_data_count(&responses[0]), Some(2));
}

#[rstest]
fn test_continuous_future_request_start_after_end_emits_empty_parent_response(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let clock = data_engine_clock_at(20);
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let pre_instrument_id = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let post_instrument_id = add_es_contract(&cache, "ESM24.GLBX", "ESM24");

    let venue = Venue::from("GLBX");
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let parent_id = UUID4::new();
    let target_bar_type = BarType::from("ES.GLBX-2-TICK-LAST-INTERNAL");
    let params = params_from_json(json!({
        "continuous_future_adjustment_mode": "BACKWARD_SPREAD",
        "continuous_future_transitions": [
            {
                "transition_time_ns": 10,
                "pre_instrument_id": pre_instrument_id.to_string(),
                "post_instrument_id": post_instrument_id.to_string(),
                "pre_price": "100.00",
                "post_price": "110.00"
            }
        ]
    }));
    let (response_handler, response_saver) =
        get_response_saving_handler::<BarsResponse>(Some(Ustr::from("continuous-empty-bounds")));
    msgbus::register_response_handler(&parent_id, response_handler);

    let request = RequestBars::new(
        target_bar_type,
        Some(UnixNanos::from(20).to_datetime_utc()),
        Some(UnixNanos::from(10).to_datetime_utc()),
        None,
        Some(client_id),
        parent_id,
        UnixNanos::default(),
        Some(params),
    );
    data_engine
        .execute_request(RequestCommand::Bars(request))
        .unwrap();

    let responses = response_saver.get_messages();
    assert!(recorder.borrow().is_empty());
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].correlation_id, parent_id);
    assert!(responses[0].data.is_empty());
    assert_eq!(responses[0].start, Some(UnixNanos::from(20)));
    assert_eq!(responses[0].end, Some(UnixNanos::from(10)));
    assert_eq!(response_data_count(&responses[0]), None);
}

#[rstest]
fn test_continuous_future_request_walks_segments_and_applies_adjustments(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    clock
        .borrow_mut()
        .as_any_mut()
        .downcast_mut::<VirtualClock>()
        .unwrap()
        .advance_time(UnixNanos::from(20), true);
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let pre_instrument = make_es_future("ESH24.GLBX", "ESH24");
    let post_instrument = make_es_future("ESM24.GLBX", "ESM24");
    let pre_instrument_id = pre_instrument.id;
    let post_instrument_id = post_instrument.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::FuturesContract(pre_instrument))
        .unwrap();
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::FuturesContract(post_instrument))
        .unwrap();

    let venue = Venue::from("GLBX");
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let parent_id = UUID4::new();
    let target_bar_type = BarType::from("ES.GLBX-2-TICK-LAST-INTERNAL");

    let params = || -> Params {
        serde_json::from_value(json!({
            "continuous_future_adjustment_mode": "BACKWARD_SPREAD",
            "continuous_future_transitions": [
                {
                    "transition_time_ns": 10,
                    "pre_instrument_id": pre_instrument_id.to_string(),
                    "post_instrument_id": post_instrument_id.to_string(),
                    "pre_price": "100.00",
                    "post_price": "110.00"
                }
            ]
        }))
        .unwrap()
    };

    let (response_handler, response_saver) =
        get_response_saving_handler::<BarsResponse>(Some(Ustr::from("continuous-future-response")));
    msgbus::register_response_handler(&parent_id, response_handler);

    let request = RequestBars::new(
        target_bar_type,
        Some(UnixNanos::from(0).to_datetime_utc()),
        Some(UnixNanos::from(20).to_datetime_utc()),
        None,
        Some(client_id),
        parent_id,
        UnixNanos::default(),
        Some(params()),
    );

    data_engine
        .execute_request(RequestCommand::Bars(request))
        .unwrap();

    let first_child = recorded_trades_request(&recorder, 0);
    assert_eq!(
        first_child.single_instrument_id().unwrap(),
        pre_instrument_id
    );
    assert_eq!(first_child.start.map(|dt| dt.as_nanosecond()), Some(0));
    assert_eq!(first_child.end.map(|dt| dt.as_nanosecond()), Some(10));
    let first_child_params_ref = first_child.params.as_ref().unwrap();
    let parent_id_str = parent_id.to_string();
    assert_eq!(
        first_child_params_ref.get_str("continuous_future_parent_request_id"),
        Some(parent_id_str.as_str()),
    );
    assert!(!first_child_params_ref.contains_key("continuous_future_transitions"));
    assert!(!first_child_params_ref.contains_key("bar_types"));
    let mut first_response_params = IndexMap::clone(first_child.params.as_ref().unwrap());
    first_response_params.insert("data_count".to_string(), json!(7));

    data_engine.response(DataResponse::Trades(TradesResponse::new(
        first_child.request_id,
        client_id,
        pre_instrument_id,
        vec![make_trade(pre_instrument_id, "100.00", 1, "pre-1", 1)],
        Some(UnixNanos::from(0)),
        Some(UnixNanos::from(10)),
        UnixNanos::from(1),
        Some(Params::new(first_response_params)),
    )));

    assert!(response_saver.get_messages().is_empty());
    assert_eq!(recorder.borrow().len(), 2);

    let second_child = recorded_trades_request(&recorder, 1);
    assert_eq!(
        second_child.single_instrument_id().unwrap(),
        post_instrument_id
    );
    assert_eq!(second_child.start.map(|dt| dt.as_nanosecond()), Some(11));
    assert_eq!(second_child.end.map(|dt| dt.as_nanosecond()), Some(20));
    let mut second_response_params = IndexMap::clone(second_child.params.as_ref().unwrap());
    second_response_params.insert("data_count".to_string(), json!(8));
    data_engine.response(DataResponse::Trades(TradesResponse::new(
        second_child.request_id,
        client_id,
        post_instrument_id,
        vec![make_trade(post_instrument_id, "111.00", 1, "post-1", 11)],
        Some(UnixNanos::from(11)),
        Some(UnixNanos::from(20)),
        UnixNanos::from(11),
        Some(Params::new(second_response_params)),
    )));

    let cached_bar = cache.borrow().bar(&target_bar_type).copied().unwrap();
    assert_eq!(cached_bar.open, Price::from("110.00"));
    assert_eq!(cached_bar.close, Price::from("111.00"));
    assert_eq!(cached_bar.volume, Quantity::from(2));
    let target_instrument = cache
        .borrow()
        .instrument(&target_bar_type.instrument_id())
        .cloned()
        .unwrap();

    let InstrumentAny::FuturesContract(target_instrument) = target_instrument else {
        panic!("Expected synthesized futures contract");
    };

    assert_eq!(target_instrument.id, target_bar_type.instrument_id());
    assert_eq!(
        target_instrument.raw_symbol,
        target_bar_type.instrument_id().symbol
    );
    assert_eq!(target_instrument.activation_ns, UnixNanos::default());
    assert_eq!(target_instrument.expiration_ns, UnixNanos::default());

    let responses = response_saver.get_messages();
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].correlation_id, parent_id);
    assert!(responses[0].data.is_empty());
    assert_eq!(response_data_count(&responses[0]), Some(15));

    let second_parent_id = UUID4::new();

    let second_request = RequestBars::new(
        target_bar_type,
        Some(UnixNanos::from(0).to_datetime_utc()),
        Some(UnixNanos::from(20).to_datetime_utc()),
        None,
        Some(client_id),
        second_parent_id,
        UnixNanos::default(),
        Some(params()),
    );

    data_engine
        .execute_request(RequestCommand::Bars(second_request))
        .unwrap();

    assert_eq!(recorder.borrow().len(), 3);

    match recorder.borrow()[2].clone() {
        DataCommand::Request(RequestCommand::Trades(request)) => {
            assert_eq!(request.single_instrument_id().unwrap(), pre_instrument_id);
        }
        other => panic!("Expected repeated continuous future child request, was {other:?}"),
    }
}

#[rstest]
fn test_continuous_future_request_cleans_up_after_first_dispatch_error(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let clock = data_engine_clock_at(20);
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let pre_instrument_id = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let post_instrument_id = add_es_contract(&cache, "ESM24.GLBX", "ESM24");

    let venue = Venue::from("GLBX");
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let failing_client =
        FailingRequestDataClient::new(client_id, Some(venue), "request dispatch failed");
    let adapter =
        DataClientAdapter::new(client_id, Some(venue), true, true, Box::new(failing_client));
    data_engine.register_client(adapter, None);

    let parent_id = UUID4::new();
    let target_bar_type = BarType::from("ES.GLBX-2-TICK-LAST-INTERNAL");

    let params = || {
        params_from_json(json!({
            "continuous_future_adjustment_mode": "BACKWARD_SPREAD",
            "continuous_future_transitions": [
                {
                    "transition_time_ns": 10,
                    "pre_instrument_id": pre_instrument_id.to_string(),
                    "post_instrument_id": post_instrument_id.to_string(),
                    "pre_price": "100.00",
                    "post_price": "110.00"
                }
            ]
        }))
    };

    let request = RequestBars::new(
        target_bar_type,
        Some(UnixNanos::from(0).to_datetime_utc()),
        Some(UnixNanos::from(20).to_datetime_utc()),
        None,
        Some(client_id),
        parent_id,
        UnixNanos::default(),
        Some(params()),
    );
    let result = data_engine.execute_request(RequestCommand::Bars(request));

    assert_eq!(stub_msgbus.borrow().res_count(), 1);
    let err = result.expect_err("first child dispatch should fail");
    assert_eq!(
        err.to_string(),
        format!("Data client {client_id} request failed")
    );
    assert!(format!("{err:#}").contains("request dispatch failed"));

    data_engine.deregister_client(&client_id);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let retry = RequestBars::new(
        target_bar_type,
        Some(UnixNanos::from(0).to_datetime_utc()),
        Some(UnixNanos::from(20).to_datetime_utc()),
        None,
        Some(client_id),
        parent_id,
        UnixNanos::default(),
        Some(params()),
    );
    data_engine
        .execute_request(RequestCommand::Bars(retry))
        .unwrap();

    let child = recorded_trades_request(&recorder, 0);
    assert_eq!(recorder.borrow().len(), 1);
    assert_eq!(child.single_instrument_id().unwrap(), pre_instrument_id);
}

#[rstest]
fn test_continuous_future_request_emits_parent_response_on_later_dispatch_error(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let clock = data_engine_clock_at(20);
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let pre_instrument_id = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let post_instrument_id = add_es_contract(&cache, "ESM24.GLBX", "ESM24");

    let venue = Venue::from("GLBX");
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        Rc::new(RefCell::new(Cache::default())),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let parent_id = UUID4::new();
    let target_bar_type = BarType::from("ES.GLBX-2-TICK-LAST-INTERNAL");
    let params = params_from_json(json!({
        "continuous_future_adjustment_mode": "BACKWARD_SPREAD",
        "continuous_future_transitions": [
            {
                "transition_time_ns": 10,
                "pre_instrument_id": pre_instrument_id.to_string(),
                "post_instrument_id": post_instrument_id.to_string(),
                "pre_price": "100.00",
                "post_price": "110.00"
            }
        ]
    }));
    let (response_handler, response_saver) = get_typed_message_saving_handler::<DataResponseEnvelope>(
        Some(Ustr::from("continuous-dispatch-error")),
    );
    msgbus::register_response_handler(&parent_id, response_handler);

    let request = RequestBars::new(
        target_bar_type,
        Some(UnixNanos::from(0).to_datetime_utc()),
        Some(UnixNanos::from(20).to_datetime_utc()),
        None,
        Some(client_id),
        parent_id,
        UnixNanos::default(),
        Some(params),
    );
    data_engine
        .execute_request(RequestCommand::Bars(request))
        .unwrap();

    let child = recorded_trades_request(&recorder, 0);
    data_engine.deregister_client(&client_id);
    data_engine.response(DataResponse::Trades(TradesResponse::new(
        child.request_id,
        client_id,
        child.single_instrument_id().unwrap(),
        vec![make_trade(
            child.single_instrument_id().unwrap(),
            "100.00",
            1,
            "pre-1",
            1,
        )],
        Some(UnixNanos::from(0)),
        Some(UnixNanos::from(9)),
        UnixNanos::from(1),
        child.params,
    )));

    assert_eq!(stub_msgbus.borrow().res_count(), 1);
    let responses = response_saver.get_messages();
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].correlation_id(), &parent_id);
    assert!(responses[0].completed());
    assert!(responses[0].response().is_none());
    let reason = format!(
        "Cannot handle request: no client found for {:?} {:?}",
        Some(client_id),
        Some(venue)
    );
    assert_eq!(responses[0].failure_reason(), Some(reason.as_str()));
    assert_eq!(
        cache
            .borrow()
            .trade(&pre_instrument_id)
            .map(|trade| trade.ts_init),
        Some(UnixNanos::from(1))
    );
    assert_eq!(recorder.borrow().len(), 1);
}

#[rstest]
fn test_continuous_future_params_require_request_bars(
    audusd_sim: CurrencyPair,
    client_id: ClientId,
) {
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let mut data_engine = DataEngine::new(clock, cache, None);
    let params: Params = serde_json::from_value(json!({
        "continuous_future_transitions": []
    }))
    .unwrap();

    let request = RequestTrades::new(
        audusd_sim.id,
        None,
        None,
        None,
        Some(client_id),
        UUID4::new(),
        UnixNanos::default(),
        Some(params),
    );

    let result = data_engine.execute_request(RequestCommand::Trades(request));

    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("RequestBars"));
}

#[rstest]
#[case(
    json!({"pre_instrument_id": "ESH24"}),
    json!({}),
    "Invalid continuous future transition instrument id"
)]
#[case(
    json!({"transition_time_ns": null}),
    json!({}),
    "Invalid continuous future transition_time_ns"
)]
#[case(
    json!({"pre_price": "not-a-price"}),
    json!({}),
    "Invalid continuous future transition price"
)]
#[case(
    json!({"post_price": "0"}),
    json!({"continuous_future_adjustment_mode": "FORWARD_RATIO"}),
    "Continuous future ratio adjustment requires positive prices"
)]
#[case(
    json!({"pre_price": "0"}),
    json!({"continuous_future_adjustment_mode": "BACKWARD_RATIO"}),
    "Continuous future ratio adjustment requires positive prices"
)]
#[case(
    json!({}),
    json!({"last_post_instrument_id": "ESZ24.GLBX"}),
    "Continuous future last_post_instrument_id ESZ24.GLBX was not found in transitions"
)]
#[case(
    json!({}),
    json!({"first_pre_instrument_id": "ESZ24.GLBX"}),
    "Continuous future first_pre_instrument_id ESZ24.GLBX was not found in transitions"
)]
fn test_continuous_future_request_rejects_invalid_transition_metadata(
    #[from(stub_msgbus)] _stub_msgbus: Rc<RefCell<MessageBus>>,
    data_engine: Rc<RefCell<DataEngine>>,
    #[case] transition_overrides: Value,
    #[case] params_overrides: Value,
    #[case] expected: &str,
) {
    let mut transition = json!({
        "transition_time_ns": 10,
        "pre_instrument_id": "ESH24.GLBX",
        "post_instrument_id": "ESM24.GLBX",
        "pre_price": "100.00",
        "post_price": "110.00"
    });
    let transition_row = transition.as_object_mut().unwrap();
    for (key, value) in transition_overrides.as_object().unwrap() {
        transition_row.insert(key.clone(), value.clone());
    }

    let mut params_value = json!({
        "continuous_future_adjustment_mode": "BACKWARD_SPREAD",
        "continuous_future_transitions": [transition]
    });
    let params_row = params_value.as_object_mut().unwrap();
    for (key, value) in params_overrides.as_object().unwrap() {
        params_row.insert(key.clone(), value.clone());
    }

    let params = params_from_json(params_value);
    let request = continuous_future_validation_request(params);

    let error = data_engine
        .borrow_mut()
        .execute_request(request)
        .unwrap_err();

    assert!(error.to_string().starts_with(expected), "{error}");
}

#[rstest]
#[case::raw_mark(
    &["ES.GLBX-5-MINUTE-MARK-INTERNAL"],
    "Cannot request ES.GLBX-5-MINUTE-MARK-INTERNAL: historical MARK and INDEX aggregation requires source bars"
)]
#[case::raw_index(
    &["ES.GLBX-5-MINUTE-INDEX-INTERNAL"],
    "Cannot request ES.GLBX-5-MINUTE-INDEX-INTERNAL: historical MARK and INDEX aggregation requires source bars"
)]
#[case::disconnected_price(
    &["ES.GLBX-5-MINUTE-LAST-INTERNAL", "ES.GLBX-10-MINUTE-INDEX-INTERNAL@5-MINUTE-INTERNAL"],
    "Cannot aggregate ES.GLBX-10-MINUTE-INDEX-INTERNAL@5-MINUTE-INTERNAL from ES.GLBX-5-MINUTE-LAST-INTERNAL: the specified source bar chain is disconnected"
)]
#[case::disconnected_interval(
    &["ES.GLBX-2-MINUTE-INDEX-INTERNAL@1-MINUTE-EXTERNAL", "ES.GLBX-10-MINUTE-INDEX-INTERNAL@5-MINUTE-INTERNAL"],
    "Cannot aggregate ES.GLBX-10-MINUTE-INDEX-INTERNAL@5-MINUTE-INTERNAL from ES.GLBX-2-MINUTE-INDEX-INTERNAL: the specified source bar chain is disconnected"
)]
#[case::same_external_source(
    &["ES.GLBX-5-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL", "ES.GLBX-15-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL"],
    "Cannot aggregate ES.GLBX-15-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL from ES.GLBX-5-MINUTE-LAST-INTERNAL: the specified source bar chain is disconnected"
)]
#[case::same_trades(
    &["ES.GLBX-5-MINUTE-LAST-INTERNAL", "ES.GLBX-15-MINUTE-LAST-INTERNAL"],
    "Cannot aggregate ES.GLBX-15-MINUTE-LAST-INTERNAL from ES.GLBX-5-MINUTE-LAST-INTERNAL: the specified source bar chain is disconnected"
)]
#[case::cycle(
    &["ES.GLBX-5-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL", "ES.GLBX-10-MINUTE-LAST-INTERNAL@15-MINUTE-INTERNAL", "ES.GLBX-15-MINUTE-LAST-INTERNAL@10-MINUTE-INTERNAL"],
    "Cannot request ES.GLBX-10-MINUTE-LAST-INTERNAL@15-MINUTE-INTERNAL: its source bar types form a circle"
)]
#[case::duplicate_source(
    &["ES.GLBX-5-MINUTE-INDEX-INTERNAL@1-MINUTE-EXTERNAL", "ES.GLBX-5-MINUTE-INDEX-INTERNAL@5-MINUTE-INTERNAL"],
    "Cannot aggregate ES.GLBX-5-MINUTE-INDEX-INTERNAL@5-MINUTE-INTERNAL: ES.GLBX-5-MINUTE-INDEX-INTERNAL already has a source"
)]
fn test_continuous_future_request_rejects_invalid_bar_chains(
    #[from(stub_msgbus)] _stub_msgbus: Rc<RefCell<MessageBus>>,
    data_engine: Rc<RefCell<DataEngine>>,
    #[case] bar_types: &[&str],
    #[case] expected: &str,
) {
    let pre_id = InstrumentId::from("ESH24.GLBX");
    let post_id = InstrumentId::from("ESM24.GLBX");
    let mut params = IndexMap::clone(&continuous_future_transitions_params(10, pre_id, post_id));
    params.insert("bar_types".to_owned(), json!(bar_types));
    let request = continuous_future_validation_request(Params::new(params));

    let error = data_engine
        .borrow_mut()
        .execute_request(request)
        .unwrap_err();

    assert_eq!(error.to_string(), expected);
}

#[rstest]
#[case::empty(None, None, "Continuous future transitions must not be empty")]
#[case::unsorted(
    Some(9),
    Some("ESM24.GLBX"),
    "Continuous future transition times must be strictly increasing"
)]
#[case::discontinuous(
    Some(20),
    Some("ESZ24.GLBX"),
    "Continuous future chain discontinuity for ES.GLBX-1-TICK-LAST-INTERNAL: previous post ESM24.GLBX != current pre ESZ24.GLBX"
)]
fn test_continuous_future_request_rejects_invalid_transition_chains(
    #[from(stub_msgbus)] _stub_msgbus: Rc<RefCell<MessageBus>>,
    data_engine: Rc<RefCell<DataEngine>>,
    #[case] second_time: Option<u64>,
    #[case] second_pre: Option<&str>,
    #[case] expected: &str,
) {
    let first = json!({
        "transition_time_ns": 10,
        "pre_instrument_id": "ESH24.GLBX",
        "post_instrument_id": "ESM24.GLBX",
        "pre_price": "100.00",
        "post_price": "110.00"
    });

    let transitions = second_time.map_or_else(Vec::new, |time| {
        vec![
            first,
            json!({
                "transition_time_ns": time,
                "pre_instrument_id": second_pre.unwrap(),
                "post_instrument_id": "ESU24.GLBX",
                "pre_price": "120.00",
                "post_price": "150.00"
            }),
        ]
    });

    let params = params_from_json(json!({"continuous_future_transitions": transitions}));
    let request = continuous_future_validation_request(params);

    let error = data_engine
        .borrow_mut()
        .execute_request(request)
        .unwrap_err();

    assert!(error.to_string().starts_with(expected), "{error}");
}

fn continuous_future_validation_request(params: Params) -> RequestCommand {
    RequestCommand::Bars(RequestBars::new(
        BarType::from("ES.GLBX-1-TICK-LAST-INTERNAL"),
        None,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        Some(params),
    ))
}

#[rstest]
fn test_subscribe_continuous_future_bars_dispatches_child_trade_subscription(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let pre_id = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let post_id = add_es_contract(&cache, "ESM24.GLBX", "ESM24");

    let (data_engine, test_clock, recorder) =
        register_continuous_future_subscription_engine(Rc::clone(&cache), 0);

    let target_bar_type = BarType::from("ES.GLBX-1-TICK-LAST-INTERNAL");
    let parent_id = UUID4::new();
    let params = continuous_future_transitions_params(10, pre_id, post_id);

    let sub = SubscribeBars::new(
        target_bar_type,
        Some(client_id),
        Some(Venue::from("XNAS")),
        parent_id,
        UnixNanos::default(),
        None,
        Some(params),
    );
    data_engine
        .borrow_mut()
        .execute(DataCommand::Subscribe(SubscribeCommand::Bars(sub)));

    assert_eq!(recorder.borrow().len(), 1);

    let DataCommand::Subscribe(SubscribeCommand::Trades(child)) = recorder.borrow()[0].clone()
    else {
        panic!(
            "expected child SubscribeTrades, was {:?}",
            recorder.borrow()[0]
        );
    };

    assert_eq!(child.single_instrument_id().unwrap(), pre_id);
    assert_eq!(child.venue, Some(Venue::from("GLBX")));
    assert_eq!(child.correlation_id, Some(parent_id));
    let child_params = child.params.as_ref().unwrap();
    assert!(!child_params.contains_key("continuous_future_transitions"));
    assert!(!child_params.contains_key("continuous_future_adjustment_mode"));
    assert!(!child_params.contains_key("bar_types"));

    // Continuous instrument was synthesized into the cache
    assert!(
        cache
            .borrow()
            .instrument(&target_bar_type.instrument_id())
            .is_some()
    );

    // Timer scheduled for the upcoming transition
    let timer_names: Vec<String> = test_clock
        .borrow()
        .timer_names()
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert!(
        timer_names
            .iter()
            .any(|name| name.starts_with("continuous-future-roll:")),
        "expected continuous-future-roll timer, found {timer_names:?}"
    );
}

#[rstest]
fn test_subscribe_continuous_future_bars_external_uses_bar_source(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let pre_id = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let post_id = add_es_contract(&cache, "ESM24.GLBX", "ESM24");

    let (data_engine, _test_clock, recorder) =
        register_continuous_future_subscription_engine(cache, 0);

    let target_bar_type = BarType::from("ES.GLBX-1-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL");
    let params = continuous_future_transitions_params(10, pre_id, post_id);

    let sub = SubscribeBars::new(
        target_bar_type,
        Some(client_id),
        Some(Venue::from("GLBX")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(params),
    );
    data_engine
        .borrow_mut()
        .execute(DataCommand::Subscribe(SubscribeCommand::Bars(sub)));

    assert_eq!(recorder.borrow().len(), 1);

    let DataCommand::Subscribe(SubscribeCommand::Bars(child)) = recorder.borrow()[0].clone() else {
        panic!(
            "expected child SubscribeBars, was {:?}",
            recorder.borrow()[0]
        );
    };

    assert_eq!(
        child.single_bar_type().unwrap(),
        BarType::from("ESH24.GLBX-1-MINUTE-LAST-EXTERNAL")
    );
}

#[rstest]
#[case::default_alignment(0)]
#[case::origin_offset(250_000_000)]
fn test_continuous_future_time_bar_close_order_matches_actual_source(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    #[case] offset_ns: u64,
) {
    let _ = stub_msgbus;
    let cache = Rc::new(RefCell::new(Cache::default()));
    let pre_id = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let post_id = add_es_contract(&cache, "ESM24.GLBX", "ESM24");
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let start = UnixNanos::from(3_500_000_000);
    let close = UnixNanos::from(4_000_000_000 + offset_ns);
    clock.borrow_mut().set_time(start);

    let config = DataEngineConfig {
        time_bars_interval_type: BarIntervalType::RightOpen,
        ..DataEngineConfig::default()
    };

    let engine = Rc::new(RefCell::new(DataEngine::new(
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        Rc::clone(&cache),
        Some(config),
    )));

    DataEngine::register_msgbus_handlers(&engine);
    let recorder = Rc::default();
    register_mock_client(
        Rc::clone(&clock),
        cache,
        client_id,
        Venue::from("GLBX"),
        None,
        &recorder,
        &mut engine.borrow_mut(),
    );
    let bar_fed = BarType::from("ES.GLBX-1-SECOND-LAST-INTERNAL@1-SECOND-EXTERNAL");
    let tick_fed = BarType::from("ES.GLBX-2-SECOND-LAST-INTERNAL@1-SECOND-INTERNAL");
    let mut params = IndexMap::clone(&continuous_future_transitions_params(
        5_000_000_000,
        pre_id,
        post_id,
    ));

    if offset_ns != 0 {
        params.insert("origin_offset".to_owned(), json!(offset_ns));
    }
    let params = Params::new(params);

    for bar_type in [bar_fed, tick_fed] {
        engine
            .borrow_mut()
            .execute(DataCommand::Subscribe(SubscribeCommand::Bars(
                SubscribeBars::new(
                    bar_type,
                    Some(client_id),
                    Some(Venue::from("GLBX")),
                    UUID4::new(),
                    start,
                    None,
                    Some(params.clone()),
                ),
            )));
    }

    let events = clock.borrow_mut().advance_time(close, true);
    let [bar_timer, tick_timer]: [_; 2] = clock.borrow().match_handlers(events).try_into().unwrap();

    let closes_before_data = |handler| {
        engine
            .borrow()
            .is_time_bar_close_before_data(handler, |_| false)
    };

    assert!(!closes_before_data(&bar_timer));
    assert!(closes_before_data(&tick_timer));

    tick_timer.run();
    assert_eq!(
        engine
            .borrow()
            .bar_aggregation_snapshots(bar_fed.instrument_id())
            .find(|snapshot| snapshot.bar_type == bar_fed.standard())
            .unwrap()
            .next_close,
        Some(close),
    );
}

#[rstest]
fn test_continuous_future_subscription_transition_swaps_source(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    #[values(false, true)] backtest_override: bool,
) {
    let _ = stub_msgbus;
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let pre_id = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let post_id = add_es_contract(&cache, "ESM24.GLBX", "ESM24");

    let (data_engine, test_clock, recorder) =
        register_continuous_future_subscription_engine(Rc::clone(&cache), 0);

    let target_bar_type = BarType::from("ES.GLBX-1-TICK-LAST-INTERNAL");
    let transition_ns = 10_u64;
    let params = continuous_future_transitions_params(transition_ns, pre_id, post_id);

    let sub = SubscribeBars::new(
        target_bar_type,
        Some(client_id),
        Some(Venue::from("GLBX")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(params),
    );
    data_engine
        .borrow_mut()
        .execute(DataCommand::Subscribe(SubscribeCommand::Bars(sub)));
    assert_eq!(recorder.borrow().len(), 1);

    // Trade in the pre segment publishes a bar adjusted by the BACKWARD_SPREAD offset,
    // post_price - pre_price = +5.
    data_engine
        .borrow_mut()
        .process_data(Data::Trade(make_trade(pre_id, "100.00", 1, "pre-1", 1)));
    let pre_bar = cache
        .borrow()
        .bar(&target_bar_type)
        .copied()
        .expect("expected pre-transition bar in cache");
    assert_eq!(pre_bar.open, Price::from("105.00"));

    let backtest_recorder = Rc::new(RefCell::new(Vec::new()));

    if backtest_override {
        let backtest = ClientId::from("BACKTEST");
        let mut engine = data_engine.borrow_mut();
        register_mock_client(
            Rc::clone(&test_clock),
            Rc::clone(&cache),
            backtest,
            pre_id.venue,
            None,
            &backtest_recorder,
            &mut engine,
        );

        let independent = SubscribeTrades::new(
            pre_id,
            Some(backtest),
            Some(pre_id.venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );

        engine.execute(DataCommand::Subscribe(SubscribeCommand::Trades(
            independent,
        )));
    }

    let events = test_clock
        .borrow_mut()
        .advance_time(UnixNanos::from(transition_ns + 1), true);
    let handlers = test_clock.borrow().match_handlers(events);
    for handler in handlers {
        handler.callback.call(handler.event);
    }

    assert_eq!(
        recorder.borrow().len(),
        if backtest_override { 2 } else { 3 }
    );

    let DataCommand::Unsubscribe(UnsubscribeCommand::Trades(unsub)) = recorder.borrow()[1].clone()
    else {
        panic!(
            "expected child UnsubscribeTrades, was {:?}",
            recorder.borrow()[1]
        );
    };

    assert_eq!(unsub.single_instrument_id().unwrap(), pre_id);

    let post_recorder = if backtest_override {
        assert_eq!(backtest_recorder.borrow().len(), 2);
        &backtest_recorder
    } else {
        &recorder
    };

    let post_commands = post_recorder.borrow();

    let Some(DataCommand::Subscribe(SubscribeCommand::Trades(sub2))) = post_commands.last() else {
        panic!("expected a child trade subscription for the post segment");
    };

    assert_eq!(sub2.single_instrument_id().unwrap(), post_id);
    drop(post_commands);

    // Trade in the post segment now publishes a bar with no adjustment for the final
    // segment, BACKWARD_SPREAD cumulative offset is zero.
    data_engine
        .borrow_mut()
        .process_data(Data::Trade(make_trade(post_id, "110.00", 1, "post-1", 11)));
    let post_bar = cache.borrow().bar(&target_bar_type).copied().unwrap();
    assert_eq!(post_bar.open, Price::from("110.00"));

    let release = UnsubscribeBars::new(
        target_bar_type,
        Some(client_id),
        Some(Venue::from("GLBX")),
        UUID4::new(),
        UnixNanos::from(12),
        None,
        None,
    );

    let mut engine = data_engine.borrow_mut();
    engine.execute(DataCommand::Unsubscribe(UnsubscribeCommand::Bars(release)));
    assert!(matches!(
        post_recorder.borrow().last(),
        Some(DataCommand::Unsubscribe(UnsubscribeCommand::Trades(cmd)))
            if cmd.instrument_ids == [post_id]
    ));
    assert_eq!(
        engine.subscribed_trades(),
        &[pre_id][..usize::from(backtest_override)]
    );
}

#[rstest]
fn test_unsubscribe_continuous_future_bars_tears_down_subscription(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let pre_id = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let post_id = add_es_contract(&cache, "ESM24.GLBX", "ESM24");

    let (data_engine, test_clock, recorder) =
        register_continuous_future_subscription_engine(cache, 0);

    let target_bar_type = BarType::from("ES.GLBX-1-TICK-LAST-INTERNAL");
    let params = continuous_future_transitions_params(10, pre_id, post_id);

    let sub = SubscribeBars::new(
        target_bar_type,
        Some(client_id),
        Some(Venue::from("XNAS")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(params.clone()),
    );
    data_engine
        .borrow_mut()
        .execute(DataCommand::Subscribe(SubscribeCommand::Bars(sub)));
    assert_eq!(recorder.borrow().len(), 1);

    let unsub = UnsubscribeBars::new(
        target_bar_type,
        Some(client_id),
        Some(Venue::from("XNAS")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(params),
    );
    data_engine
        .borrow_mut()
        .execute(DataCommand::Unsubscribe(UnsubscribeCommand::Bars(unsub)));

    assert_eq!(recorder.borrow().len(), 2);

    let DataCommand::Unsubscribe(UnsubscribeCommand::Trades(child)) = recorder.borrow()[1].clone()
    else {
        panic!(
            "expected child UnsubscribeTrades, was {:?}",
            recorder.borrow()[1]
        );
    };

    assert_eq!(child.single_instrument_id().unwrap(), pre_id);
    assert_eq!(child.venue, Some(Venue::from("GLBX")));

    let leftover_roll_timers = test_clock
        .borrow()
        .timer_names()
        .into_iter()
        .filter(|name| name.starts_with("continuous-future-roll:"))
        .count();
    assert_eq!(leftover_roll_timers, 0);
}

#[rstest]
fn test_continuous_future_subscription_idempotent_resubscribe(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let pre_id = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let post_id = add_es_contract(&cache, "ESM24.GLBX", "ESM24");

    let (data_engine, _test_clock, recorder) =
        register_continuous_future_subscription_engine(cache, 0);

    let target_bar_type = BarType::from("ES.GLBX-1-TICK-LAST-INTERNAL");
    let params = continuous_future_transitions_params(10, pre_id, post_id);
    let venue = Venue::from("GLBX");

    let subscribe = || {
        let sub = SubscribeBars::new(
            target_bar_type,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            Some(params.clone()),
        );
        data_engine
            .borrow_mut()
            .execute(DataCommand::Subscribe(SubscribeCommand::Bars(sub)));
    };

    let unsubscribe = || {
        let unsub = UnsubscribeBars::new(
            target_bar_type,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            Some(params.clone()),
        );
        data_engine
            .borrow_mut()
            .execute(DataCommand::Unsubscribe(UnsubscribeCommand::Bars(unsub)));
    };

    subscribe();
    unsubscribe();
    subscribe();

    assert_eq!(recorder.borrow().len(), 3);

    let kinds: Vec<&'static str> = recorder
        .borrow()
        .iter()
        .map(|cmd| match cmd {
            DataCommand::Subscribe(SubscribeCommand::Trades(_)) => "sub-trades",
            DataCommand::Unsubscribe(UnsubscribeCommand::Trades(_)) => "unsub-trades",
            other => panic!("unexpected child command {other:?}"),
        })
        .collect();

    assert_eq!(kinds, vec!["sub-trades", "unsub-trades", "sub-trades"]);
}

#[rstest]
fn test_continuous_future_subscription_rejects_bar_types_param(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let pre_id = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let post_id = add_es_contract(&cache, "ESM24.GLBX", "ESM24");

    let (data_engine, test_clock, recorder) =
        register_continuous_future_subscription_engine(cache, 0);

    let target_bar_type = BarType::from("ES.GLBX-1-TICK-LAST-INTERNAL");
    let params = params_from_json(json!({
        "continuous_future_adjustment_mode": "BACKWARD_SPREAD",
        "continuous_future_transitions": [
            {
                "transition_time_ns": 10,
                "pre_instrument_id": pre_id.to_string(),
                "post_instrument_id": post_id.to_string(),
                "pre_price": "100.00",
                "post_price": "105.00"
            }
        ],
        "bar_types": ["ES.GLBX-1-TICK-LAST-INTERNAL"],
    }));

    let sub = SubscribeBars::new(
        target_bar_type,
        Some(client_id),
        Some(Venue::from("GLBX")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(params),
    );
    data_engine
        .borrow_mut()
        .execute(DataCommand::Subscribe(SubscribeCommand::Bars(sub)));

    assert!(recorder.borrow().is_empty());
    let roll_timers = test_clock
        .borrow()
        .timer_names()
        .into_iter()
        .filter(|name| name.starts_with("continuous-future-roll:"))
        .count();
    assert_eq!(roll_timers, 0);
}

#[rstest]
fn test_continuous_future_subscription_walks_multiple_transitions(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let esh = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let esm = add_es_contract(&cache, "ESM24.GLBX", "ESM24");
    let esu = add_es_contract(&cache, "ESU24.GLBX", "ESU24");

    let (data_engine, test_clock, recorder) =
        register_continuous_future_subscription_engine(cache, 0);

    let target_bar_type = BarType::from("ES.GLBX-1-TICK-LAST-INTERNAL");
    let params = params_from_json(json!({
        "continuous_future_adjustment_mode": "BACKWARD_SPREAD",
        "continuous_future_transitions": [
            {
                "transition_time_ns": 10,
                "pre_instrument_id": esh.to_string(),
                "post_instrument_id": esm.to_string(),
                "pre_price": "100.00",
                "post_price": "105.00"
            },
            {
                "transition_time_ns": 20,
                "pre_instrument_id": esm.to_string(),
                "post_instrument_id": esu.to_string(),
                "pre_price": "110.00",
                "post_price": "115.00"
            }
        ]
    }));

    let sub = SubscribeBars::new(
        target_bar_type,
        Some(client_id),
        Some(Venue::from("GLBX")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(params),
    );
    data_engine
        .borrow_mut()
        .execute(DataCommand::Subscribe(SubscribeCommand::Bars(sub)));

    let fire_timers = |clock: &Rc<RefCell<VirtualClock>>, to_ns: u64| {
        let events = clock
            .borrow_mut()
            .advance_time(UnixNanos::from(to_ns), true);
        let handlers = clock.borrow().match_handlers(events);
        for handler in handlers {
            handler.callback.call(handler.event);
        }
    };

    fire_timers(&test_clock, 11);
    fire_timers(&test_clock, 21);

    let kinds: Vec<&'static str> = recorder
        .borrow()
        .iter()
        .map(|cmd| match cmd {
            DataCommand::Subscribe(SubscribeCommand::Trades(_)) => "sub",
            DataCommand::Unsubscribe(UnsubscribeCommand::Trades(_)) => "unsub",
            other => panic!("unexpected child command {other:?}"),
        })
        .collect();

    assert_eq!(kinds, vec!["sub", "unsub", "sub", "unsub", "sub"]);

    let ids: Vec<InstrumentId> = recorder
        .borrow()
        .iter()
        .map(|cmd| match cmd {
            DataCommand::Subscribe(SubscribeCommand::Trades(c)) => {
                c.single_instrument_id().unwrap()
            }
            DataCommand::Unsubscribe(UnsubscribeCommand::Trades(c)) => {
                c.single_instrument_id().unwrap()
            }
            _ => unreachable!(),
        })
        .collect();

    assert_eq!(ids, vec![esh, esh, esm, esm, esu]);

    // No more transition timers remain after the last roll
    let leftover_roll_timers = test_clock
        .borrow()
        .timer_names()
        .into_iter()
        .filter(|name| name.starts_with("continuous-future-roll:"))
        .count();
    assert_eq!(leftover_roll_timers, 0);
}

#[rstest]
fn test_continuous_future_subscription_warns_on_unknown_unsubscribe(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let _ = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let _ = add_es_contract(&cache, "ESM24.GLBX", "ESM24");

    let (data_engine, _test_clock, recorder) =
        register_continuous_future_subscription_engine(cache, 0);

    let target_bar_type = BarType::from("ES.GLBX-1-TICK-LAST-INTERNAL");

    let unsub = UnsubscribeBars::new(
        target_bar_type,
        Some(client_id),
        Some(Venue::from("GLBX")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    data_engine
        .borrow_mut()
        .execute(DataCommand::Unsubscribe(UnsubscribeCommand::Bars(unsub)));

    // Standard bar unsubscribe path is taken; no continuous-future subscription state
    // existed so no child unsubscribe-trades is recorded.
    assert!(
        !recorder
            .borrow()
            .iter()
            .any(|cmd| matches!(cmd, DataCommand::Unsubscribe(UnsubscribeCommand::Trades(_))))
    );
}

#[rstest]
fn test_continuous_future_subscription_uses_quote_source_for_non_last_price_type(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let pre_id = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let post_id = add_es_contract(&cache, "ESM24.GLBX", "ESM24");

    let (data_engine, _test_clock, recorder) =
        register_continuous_future_subscription_engine(cache, 0);

    let target_bar_type = BarType::from("ES.GLBX-1-TICK-BID-INTERNAL");
    let params = continuous_future_transitions_params(10, pre_id, post_id);

    let sub = SubscribeBars::new(
        target_bar_type,
        Some(client_id),
        Some(Venue::from("GLBX")),
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(params),
    );
    data_engine
        .borrow_mut()
        .execute(DataCommand::Subscribe(SubscribeCommand::Bars(sub)));

    assert_eq!(recorder.borrow().len(), 1);

    let DataCommand::Subscribe(SubscribeCommand::Quotes(child)) = recorder.borrow()[0].clone()
    else {
        panic!(
            "expected child SubscribeQuotes, was {:?}",
            recorder.borrow()[0]
        );
    };

    assert_eq!(child.instrument_ids, vec![pre_id]);
}

#[rstest]
#[case::flag(
    "1-TICK-BID-INTERNAL",
    false,
    json!({"aggregate_spread_quotes": "false"}),
    "`aggregate_spread_quotes` parameter must be a boolean"
)]
#[case::flag_composite_reference(
    "5-TICK-MID-INTERNAL@1-TICK-INTERNAL",
    false,
    json!({"aggregate_spread_quotes": 1}),
    "`aggregate_spread_quotes` parameter must be a boolean"
)]
#[case::spread_setting(
    "1-TICK-BID-INTERNAL",
    true,
    json!({"aggregate_spread_quotes": true, "update_interval_seconds": 1.0}),
    "`update_interval_seconds` parameter must be an unsigned 64-bit integer number of seconds"
)]
fn test_subscribe_continuous_future_bars_rejects_invalid_quote_params(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    #[case] bar_spec: &str,
    #[case] spread_segment: bool,
    #[case] quote_params: serde_json::Value,
    #[case] expected_error: &str,
) {
    let _ = stub_msgbus;
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let pre_id = if spread_segment {
        let spread = generic_futures_spread();
        let spread_id = spread.id();
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::FuturesSpread(spread))
            .unwrap();
        add_es_contract(&cache, "ES.GLBX", "ES");
        spread_id
    } else {
        add_es_contract(&cache, "ESH24.GLBX", "ESH24")
    };
    let post_id = add_es_contract(&cache, "ESM24.GLBX", "ESM24");
    let (data_engine, test_clock, recorder) =
        register_continuous_future_subscription_engine(Rc::clone(&cache), 0);
    let target_bar_type = BarType::from(format!("ES.GLBX-{bar_spec}").as_str());
    let had_target = cache
        .borrow()
        .instrument(&target_bar_type.instrument_id())
        .is_some();
    let mut fields =
        serde_json::to_value(continuous_future_transitions_params(10, pre_id, post_id)).unwrap();

    for (key, value) in quote_params.as_object().unwrap() {
        fields[key] = value.clone();
    }
    let params = params_from_json(fields);

    let result = data_engine
        .borrow_mut()
        .execute_subscribe(SubscribeCommand::Bars(SubscribeBars::new(
            target_bar_type,
            Some(client_id),
            Some(Venue::from("GLBX")),
            UUID4::new(),
            UnixNanos::default(),
            None,
            Some(params),
        )));

    assert_eq!(result.unwrap_err().to_string(), expected_error);
    assert!(recorder.borrow().is_empty());
    assert!(test_clock.borrow().timer_names().is_empty());
    assert!(data_engine.borrow().subscribed_bars().is_empty());
    assert_eq!(
        cache
            .borrow()
            .instrument(&target_bar_type.instrument_id())
            .is_some(),
        had_target
    );
}

#[rstest]
#[case::active_segment(20, "(1)ESM4___((1))ESU4.GLBX", "ESU4.GLBX")]
#[case::later_segment(0, "(1)ESM4___((1))ESU4.GLBX", "ESU4.GLBX")]
#[case::later_segment_not_cached(0, "(1)ESU4___((1))ESZ4.GLBX", "ESZ4.GLBX")]
fn test_subscribe_continuous_future_bars_checks_settings_of_spread_segments(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    #[case] initial_ns: u64,
    #[case] spread_segment: &str,
    #[case] far_leg: &str,
) {
    let _ = stub_msgbus;
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let pre_id = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let shared_spread = generic_futures_spread();
    let shared_id = shared_spread.id();
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::FuturesSpread(shared_spread))
        .unwrap();
    let segment_id = InstrumentId::from(spread_segment);
    let (data_engine, test_clock, recorder) =
        register_continuous_future_subscription_engine(Rc::clone(&cache), initial_ns);
    let target_bar_type = BarType::from("ES.GLBX-1-TICK-BID-INTERNAL");
    let venue = Venue::from("GLBX");
    let quote_params = params_from_json(json!({
        "aggregate_spread_quotes": true,
        "update_interval_seconds": null,
    }));
    data_engine
        .borrow_mut()
        .execute_subscribe(SubscribeCommand::Quotes(SubscribeQuotes::new(
            shared_id,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            Some(quote_params.clone()),
        )))
        .unwrap();
    let mut fields =
        serde_json::to_value(continuous_future_transitions_params(10, pre_id, segment_id)).unwrap();
    fields["aggregate_spread_quotes"] = json!(true);
    fields["update_interval_seconds"] = json!(null);
    let valid_params = params_from_json(fields.clone());
    fields["update_interval_seconds"] = json!(1.0);
    let invalid_params = params_from_json(fields);
    let subscribe_bars = |params: Params| {
        SubscribeCommand::Bars(SubscribeBars::new(
            target_bar_type,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            Some(params),
        ))
    };
    let leg_handlers = |leg_id: InstrumentId| {
        msgbus::exact_subscriber_count_quotes(switchboard::get_quotes_topic(leg_id))
    };
    let commands_before = recorder.borrow().len();

    let result = data_engine
        .borrow_mut()
        .execute_subscribe(subscribe_bars(invalid_params));
    let commands_after_rejection = recorder.borrow().len();
    let bars_after_rejection = data_engine.borrow().subscribed_bars();
    let timers_after_rejection = test_clock.borrow().timer_count();
    // The subscriber releases the bars it failed to subscribe
    data_engine
        .borrow_mut()
        .execute_unsubscribe(&UnsubscribeCommand::Bars(UnsubscribeBars::new(
            target_bar_type,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        )))
        .unwrap();

    let (near_leg, shared_far_leg) = generic_futures_spread_legs();
    assert_eq!(
        result.unwrap_err().to_string(),
        "`update_interval_seconds` parameter must be an unsigned 64-bit integer number of seconds"
    );
    assert_eq!(commands_after_rejection, commands_before);
    assert_eq!(bars_after_rejection, Vec::<BarType>::new());
    assert_eq!(timers_after_rejection, 0);
    assert_eq!(
        [leg_handlers(near_leg), leg_handlers(shared_far_leg)],
        [1, 1]
    );

    if segment_id != shared_id {
        let mut spread = generic_futures_spread();
        spread.id = segment_id;
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::FuturesSpread(spread))
            .unwrap();
    }

    data_engine
        .borrow_mut()
        .execute_subscribe(subscribe_bars(valid_params))
        .unwrap();
    let events = test_clock
        .borrow_mut()
        .advance_time(UnixNanos::from(20), true);
    let handlers = test_clock.borrow().match_handlers(events);
    for handler in handlers {
        handler.callback.call(handler.event);
    }
    data_engine
        .borrow_mut()
        .execute_unsubscribe(&UnsubscribeCommand::Quotes(UnsubscribeQuotes::new(
            shared_id,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            Some(quote_params),
        )))
        .unwrap();

    assert_eq!(leg_handlers(InstrumentId::from(far_leg)), 1);
}

#[rstest]
fn test_subscribe_continuous_future_trade_bars_ignores_spread_quote_flag(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let pre_id = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let post_id = add_es_contract(&cache, "ESM24.GLBX", "ESM24");
    let (data_engine, _test_clock, recorder) =
        register_continuous_future_subscription_engine(cache, 0);
    let mut fields =
        serde_json::to_value(continuous_future_transitions_params(10, pre_id, post_id)).unwrap();
    fields["aggregate_spread_quotes"] = json!("false");
    let params = params_from_json(fields);

    data_engine
        .borrow_mut()
        .execute_subscribe(SubscribeCommand::Bars(SubscribeBars::new(
            BarType::from("ES.GLBX-1-TICK-LAST-INTERNAL"),
            Some(client_id),
            Some(Venue::from("GLBX")),
            UUID4::new(),
            UnixNanos::default(),
            None,
            Some(params),
        )))
        .unwrap();

    assert!(matches!(
        recorder.borrow().as_slice(),
        [DataCommand::Subscribe(SubscribeCommand::Trades(_))]
    ));
}

#[rstest]
fn test_continuous_future_subscription_rejected_when_roller_missing(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let pre_id = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let post_id = add_es_contract(&cache, "ESM24.GLBX", "ESM24");

    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let engine_clock = Rc::clone(&test_clock) as Rc<RefCell<dyn Clock>>;
    let mut data_engine = DataEngine::new(engine_clock, Rc::clone(&cache), None);
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    let venue = Venue::from("GLBX");
    register_mock_client(
        Rc::clone(&test_clock),
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let target_bar_type = BarType::from("ES.GLBX-1-TICK-LAST-INTERNAL");
    let params = continuous_future_transitions_params(10, pre_id, post_id);

    let sub = SubscribeBars::new(
        target_bar_type,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(params),
    );
    let result = data_engine.execute_subscribe(SubscribeCommand::Bars(sub));

    let err = result.expect_err("expected subscribe to fail without a roller");
    assert!(
        err.to_string().contains("roller is not initialized"),
        "unexpected error: {err}"
    );
    assert!(recorder.borrow().is_empty());

    let roll_timers = test_clock
        .borrow()
        .timer_names()
        .into_iter()
        .filter(|name| name.starts_with("continuous-future-roll:"))
        .count();
    assert_eq!(roll_timers, 0);
}

#[rstest]
#[case::bar("ES.GLBX-1-TICK-LAST-INTERNAL@1-MINUTE-EXTERNAL")]
#[case::quote("ES.GLBX-1-TICK-BID-INTERNAL")]
#[case::trade("ES.GLBX-1-TICK-LAST-INTERNAL")]
fn test_continuous_future_subscription_gives_data_at_transition_to_pre_contract(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    #[case] target: &str,
    #[values(0, 10)] subscribe_ns: u64,
    #[values(false, true)] data_before_timers: bool,
) {
    let _ = stub_msgbus;
    let transition_ns = 10;
    let cache = Rc::new(RefCell::new(Cache::default()));
    let pre_id = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let post_id = add_es_contract(&cache, "ESM24.GLBX", "ESM24");
    let (engine, clock, _recorder) =
        register_continuous_future_subscription_engine(Rc::clone(&cache), subscribe_ns);
    let target = BarType::from(target);
    engine
        .borrow_mut()
        .execute(DataCommand::Subscribe(SubscribeCommand::Bars(
            SubscribeBars::new(
                target,
                Some(client_id),
                Some(Venue::from("GLBX")),
                UUID4::new(),
                UnixNanos::from(subscribe_ns),
                None,
                Some(continuous_future_transitions_params(
                    transition_ns,
                    pre_id,
                    post_id,
                )),
            ),
        )));

    let send = |instrument_id: InstrumentId, price: &str, ts: u64| {
        let data = if target.is_composite() {
            let source = BarType::from(format!("{instrument_id}-1-MINUTE-LAST-EXTERNAL").as_str());
            Data::Bar(make_bar(source, price, price, price, price, 1, ts))
        } else if target.spec().price_type == PriceType::Bid {
            Data::Quote(make_quote(instrument_id, price, price, ts))
        } else {
            Data::Trade(make_trade(instrument_id, price, 1, price, ts))
        };
        engine.borrow_mut().process_data(data);
    };
    let bar = |price: &str, ts: u64| make_bar(target.standard(), price, price, price, price, 1, ts);
    let advance = |ts: u64| {
        let events = clock.borrow_mut().advance_time(UnixNanos::from(ts), true);
        clock.borrow().match_handlers(events)
    };

    let mut handlers = advance(transition_ns);
    if !data_before_timers {
        for handler in handlers.drain(..) {
            handler.callback.call(handler.event);
        }
    }
    send(pre_id, "100.00", transition_ns);
    send(post_id, "200.00", transition_ns);

    for handler in handlers {
        handler.callback.call(handler.event);
    }
    let at_transition = cache.borrow().bars(&target.standard());

    for handler in advance(transition_ns + 1) {
        handler.callback.call(handler.event);
    }
    send(pre_id, "101.00", transition_ns + 1);
    send(post_id, "110.00", transition_ns + 1);

    assert_eq!(at_transition, Some(vec![bar("105.00", transition_ns)]));
    assert_eq!(
        cache.borrow().bars(&target.standard()),
        Some(vec![
            bar("110.00", transition_ns + 1),
            bar("105.00", transition_ns),
        ])
    );
}

#[rstest]
#[case::zero(0, Some(1))]
#[case::positive(10, Some(11))]
#[case::max(u64::MAX, None)]
fn test_continuous_future_subscription_rolls_after_transition(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    #[case] transition_ns: u64,
    #[case] roll_ns: Option<u64>,
) {
    let _ = stub_msgbus;
    let cache = Rc::new(RefCell::new(Cache::default()));
    let pre_id = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let post_id = add_es_contract(&cache, "ESM24.GLBX", "ESM24");
    let (engine, clock, recorder) = register_continuous_future_subscription_engine(cache, 0);
    let target = BarType::from("ES.GLBX-1-TICK-LAST-INTERNAL");
    engine
        .borrow_mut()
        .execute(DataCommand::Subscribe(SubscribeCommand::Bars(
            SubscribeBars::new(
                target,
                Some(client_id),
                Some(Venue::from("GLBX")),
                UUID4::new(),
                UnixNanos::default(),
                None,
                Some(continuous_future_transitions_params(
                    transition_ns,
                    pre_id,
                    post_id,
                )),
            ),
        )));
    let timer_name = format!("continuous-future-roll:{target}:0");
    let scheduled_ns = clock.borrow().next_time_ns(&timer_name);

    let events = clock
        .borrow_mut()
        .advance_time(UnixNanos::from(roll_ns.unwrap_or(u64::MAX)), true);
    let handlers = clock.borrow().match_handlers(events);
    for handler in handlers {
        handler.callback.call(handler.event);
    }

    assert_eq!(scheduled_ns, roll_ns.map(UnixNanos::from));
    let sources: Vec<(bool, InstrumentId)> = recorder
        .borrow()
        .iter()
        .map(|cmd| match cmd {
            DataCommand::Subscribe(SubscribeCommand::Trades(cmd)) => {
                (true, cmd.single_instrument_id().unwrap())
            }
            DataCommand::Unsubscribe(UnsubscribeCommand::Trades(cmd)) => {
                (false, cmd.single_instrument_id().unwrap())
            }
            other => panic!("unexpected child command {other:?}"),
        })
        .collect();
    let mut expected = vec![(true, pre_id)];
    if roll_ns.is_some() {
        expected.extend([(false, pre_id), (true, post_id)]);
    }
    assert_eq!(sources, expected);
    assert!(clock.borrow().timer_names().is_empty());
}

#[rstest]
#[case::ends_at_transition(10, 20, 0, 10, &[("ESH24.GLBX", 0, 10)])]
#[case::starts_at_transition(10, 20, 10, 20, &[("ESH24.GLBX", 10, 10), ("ESM24.GLBX", 11, 20)])]
#[case::spans_transition(10, 20, 0, 20, &[("ESH24.GLBX", 0, 10), ("ESM24.GLBX", 11, 20)])]
#[case::zero_transition(0, 20, 0, 20, &[("ESH24.GLBX", 0, 0), ("ESM24.GLBX", 1, 20)])]
#[case::max_transition(u64::MAX, 20, 0, 20, &[("ESH24.GLBX", 0, 20)])]
fn test_continuous_future_request_splits_range_at_transition(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    #[case] transition_ns: u64,
    #[case] now_ns: u64,
    #[case] start_ns: u64,
    #[case] end_ns: u64,
    #[case] expected: &[(&str, u64, u64)],
) {
    let _ = stub_msgbus;
    let cache = Rc::new(RefCell::new(Cache::default()));
    let pre_id = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let post_id = add_es_contract(&cache, "ESM24.GLBX", "ESM24");
    let mut engine = DataEngine::new(data_engine_clock_at(now_ns), Rc::clone(&cache), None);
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::new(RefCell::new(VirtualClock::new())),
        cache,
        client_id,
        Venue::from("GLBX"),
        None,
        &recorder,
        &mut engine,
    );
    let parent_id = UUID4::new();
    let (handler, saver) = get_response_saving_handler::<BarsResponse>(None);
    msgbus::register_response_handler(&parent_id, handler);
    engine
        .execute_request(RequestCommand::Bars(RequestBars::new(
            BarType::from("ES.GLBX-2-TICK-LAST-INTERNAL"),
            Some(UnixNanos::from(start_ns).to_datetime_utc()),
            Some(UnixNanos::from(end_ns).to_datetime_utc()),
            None,
            Some(client_id),
            parent_id,
            UnixNanos::default(),
            Some(continuous_future_transitions_params(
                transition_ns,
                pre_id,
                post_id,
            )),
        )))
        .unwrap();

    let mut segments = Vec::new();

    while saver.get_messages().is_empty() && segments.len() <= expected.len() {
        let child = recorded_trades_request(&recorder, segments.len());
        let instrument_id = child.single_instrument_id().unwrap();
        let nanos = |datetime: Option<jiff::Timestamp>| {
            u64::try_from(datetime.unwrap().as_nanosecond()).unwrap()
        };
        segments.push((
            instrument_id.to_string(),
            nanos(child.start),
            nanos(child.end),
        ));
        engine.response(DataResponse::Trades(TradesResponse::new(
            child.request_id,
            client_id,
            instrument_id,
            Vec::new(),
            None,
            None,
            UnixNanos::default(),
            child.params,
        )));
    }

    let expected: Vec<(String, u64, u64)> = expected
        .iter()
        .map(|&(instrument_id, start, end)| (instrument_id.to_string(), start, end))
        .collect();
    assert_eq!(segments, expected);
    assert_eq!(recorder.borrow().len(), expected.len());
    assert_eq!(saver.get_messages().len(), 1);
}

fn recorded_bars_request(recorder: &Rc<RefCell<Vec<DataCommand>>>, index: usize) -> RequestBars {
    match recorder.borrow()[index].clone() {
        DataCommand::Request(RequestCommand::Bars(request)) => request,
        other => panic!("Expected child bar request, was {other:?}"),
    }
}

fn recorded_trades_request(
    recorder: &Rc<RefCell<Vec<DataCommand>>>,
    index: usize,
) -> RequestTrades {
    match recorder.borrow()[index].clone() {
        DataCommand::Request(RequestCommand::Trades(request)) => request,
        other => panic!("Expected child trade request, was {other:?}"),
    }
}

fn recorded_quotes_request(
    recorder: &Rc<RefCell<Vec<DataCommand>>>,
    index: usize,
) -> RequestQuotes {
    match recorder.borrow()[index].clone() {
        DataCommand::Request(RequestCommand::Quotes(request)) => request,
        other => panic!("Expected child quote request, was {other:?}"),
    }
}

fn continuous_future_transitions_params(
    transition_time_ns: u64,
    pre_id: InstrumentId,
    post_id: InstrumentId,
) -> Params {
    params_from_json(json!({
        "continuous_future_adjustment_mode": "BACKWARD_SPREAD",
        "continuous_future_transitions": [
            {
                "transition_time_ns": transition_time_ns,
                "pre_instrument_id": pre_id.to_string(),
                "post_instrument_id": post_id.to_string(),
                "pre_price": "100.00",
                "post_price": "105.00"
            }
        ]
    }))
}

#[expect(
    clippy::type_complexity,
    reason = "test setup returns coupled engine, clock, and command recorder handles"
)]
fn register_continuous_future_subscription_engine(
    cache: Rc<RefCell<Cache>>,
    initial_ns: u64,
) -> (
    Rc<RefCell<DataEngine>>,
    Rc<RefCell<VirtualClock>>,
    Rc<RefCell<Vec<DataCommand>>>,
) {
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    test_clock
        .borrow_mut()
        .advance_time(UnixNanos::from(initial_ns), true);
    let engine_clock = Rc::clone(&test_clock) as Rc<RefCell<dyn Clock>>;

    let data_engine = Rc::new(RefCell::new(DataEngine::new(
        engine_clock,
        Rc::clone(&cache),
        None,
    )));
    DataEngine::register_msgbus_handlers(&data_engine);

    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    let client_id = ClientId::test_default();
    let venue = Venue::from("GLBX");
    let client = MockDataClient::new_with_recorder(
        Rc::clone(&test_clock) as Rc<RefCell<dyn Clock>>,
        cache,
        client_id,
        Some(venue),
        Some(Rc::clone(&recorder)),
    );
    let adapter = DataClientAdapter::new(client_id, Some(venue), true, true, Box::new(client));
    data_engine.borrow_mut().register_client(adapter, None);

    (data_engine, test_clock, recorder)
}

#[rstest]
fn test_bar_list_continuous_futures_share_and_release_child_source(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let cache = Rc::new(RefCell::new(Cache::default()));
    let pre_id = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let post_id = add_es_contract(&cache, "ESM24.GLBX", "ESM24");
    let (engine, clock, recorder) = register_continuous_future_subscription_engine(cache, 0);
    let first = BarType::from("ES.GLBX-1-TICK-LAST-INTERNAL");
    let second = BarType::from("ES.GLBX-2-TICK-LAST-INTERNAL");
    let params = continuous_future_transitions_params(10, pre_id, post_id);

    let subscribe = SubscribeBars::new(
        [first, second],
        Some(client_id),
        Some(Venue::from("GLBX")),
        UUID4::new(),
        UnixNanos::from(23),
        None,
        Some(params),
    );
    engine
        .borrow_mut()
        .execute_subscribe(SubscribeCommand::Bars(subscribe))
        .unwrap();
    assert_eq!(recorder.borrow().len(), 1);
    assert_eq!(engine.borrow().subscribed_trades(), vec![pre_id]);
    assert_eq!(engine.borrow().subscribed_bars(), vec![first, second]);
    assert_eq!(clock.borrow().timer_count(), 2);

    let release = UnsubscribeBars::new(
        [first, second],
        Some(client_id),
        Some(Venue::from("GLBX")),
        UUID4::new(),
        UnixNanos::from(31),
        None,
        None,
    );
    engine
        .borrow_mut()
        .execute_unsubscribe(&UnsubscribeCommand::Bars(release))
        .unwrap();
    let commands = recorder.borrow();

    let [
        DataCommand::Subscribe(SubscribeCommand::Trades(acquired)),
        DataCommand::Unsubscribe(UnsubscribeCommand::Trades(released)),
    ] = commands.as_slice()
    else {
        panic!("expected one child acquisition and release, was {commands:?}");
    };

    assert_eq!(released.instrument_ids, acquired.instrument_ids);
    assert_eq!(released.instrument_ids, vec![pre_id]);
    assert_eq!(released.client_id, acquired.client_id);
    assert_eq!(released.venue, acquired.venue);
    let parent_id = acquired
        .params
        .as_ref()
        .unwrap()
        .get_str("continuous_future_parent_request_id")
        .unwrap();
    assert_eq!(
        released.params,
        Some(params_from_json(
            json!({"continuous_future_parent_request_id": parent_id})
        ))
    );
    let mut expected = IndexMap::from([(
        "continuous_future_parent_request_id".to_string(),
        json!(parent_id),
    )]);

    if cfg!(feature = "streaming") {
        expected.insert("start_ns".to_string(), serde_json::Value::Null);
    }

    assert_eq!(acquired.params, Some(Params::new(expected)));
    assert_eq!(engine.borrow().subscribed_bars(), Vec::<BarType>::new());
    assert_eq!(
        engine.borrow().subscribed_trades(),
        Vec::<InstrumentId>::new()
    );
    assert_eq!(clock.borrow().timer_count(), 0);
}

#[rstest]
fn test_continuous_future_request_waits_for_completed_segment(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let cache = Rc::new(RefCell::new(Cache::default()));
    let first = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let second = add_es_contract(&cache, "ESM24.GLBX", "ESM24");
    let mut engine = DataEngine::new(data_engine_clock_at(20), Rc::clone(&cache), None);
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        client_id,
        first.venue,
        None,
        &recorder,
        &mut engine,
    );
    let root = UUID4::new();
    let params = Some(params_from_json(json!({
        "continuous_future_adjustment_mode": "BACKWARD_SPREAD",
        "continuous_future_transitions": [{"transition_time_ns": 10, "pre_instrument_id": first.to_string(), "post_instrument_id": second.to_string(), "pre_price": "100.00", "post_price": "110.00"}]
    })));
    let (handler, saver) = get_typed_message_saving_handler::<DataResponseEnvelope>(None);
    msgbus::register_response_handler(&root, handler);
    engine
        .execute_request(RequestCommand::Bars(RequestBars::new(
            BarType::from("ES.GLBX-2-TICK-LAST-INTERNAL"),
            Some(UnixNanos::from(0).to_datetime_utc()),
            Some(UnixNanos::from(20).to_datetime_utc()),
            None,
            Some(client_id),
            root,
            UnixNanos::from(0),
            params,
        )))
        .unwrap();
    let child = recorded_trades_request(&recorder, 0);
    let first_trade = make_trade(first, "100.00", 1, "first", 1);
    let second_trade = make_trade(first, "101.00", 1, "second", 2);

    for trade in [first_trade, second_trade] {
        let response = TradesResponse::new(
            child.request_id,
            client_id,
            first,
            vec![trade],
            None,
            None,
            trade.ts_init,
            child.params.clone(),
        );
        engine.response_envelope(DataResponseEnvelope::new(
            DataResponse::Trades(response),
            false,
            None,
        ));
        assert_eq!(recorder.borrow().len(), 1);
        assert!(saver.get_messages().is_empty());
    }

    engine.response_envelope(DataResponseEnvelope::terminal(child.request_id, None));
    assert_eq!(recorder.borrow().len(), 2);
    let child = recorded_trades_request(&recorder, 1);
    assert_eq!(child.instrument_ids, vec![second]);
    engine.response_envelope(DataResponseEnvelope::terminal(child.request_id, None));

    let replies = saver.get_messages();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].correlation_id(), &root);
    assert!(replies[0].completed());
    assert_eq!(replies[0].failure_reason(), None);
    assert_eq!(replies[0].response().unwrap().record_count(), Some(0));
    assert_eq!(
        replies[0]
            .response()
            .unwrap()
            .params()
            .unwrap()
            .get("data_count"),
        Some(&json!(2))
    );
    assert_eq!(cache.borrow().trade(&first), Some(&second_trade));
    assert!(
        msgbus::get_message_bus()
            .borrow()
            .get_response_handler(&root)
            .is_none()
    );
}

#[cfg(feature = "streaming")]
#[rstest]
#[case::dispatch(false, true)]
#[case::asynchronous(false, false)]
#[case::catalog_read(true, false)]
fn test_continuous_future_catalog_segment_preserves_failure_and_cleans_up(
    #[case] read_failure: bool,
    #[case] dispatch_failure: bool,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    use nautilus_common::messages::data::DataRequestFailed;
    use nautilus_model::data::NautilusDataType;
    use nautilus_persistence::catalog::traits::{CatalogQuery, CatalogReader};

    let _ = stub_msgbus;
    let cache = Rc::new(RefCell::new(Cache::default()));
    let first = add_es_contract(&cache, "ESH24.GLBX", "ESH24");
    let second = add_es_contract(&cache, "ESM24.GLBX", "ESM24");
    let mut engine = DataEngine::new(data_engine_clock_at(20), Rc::clone(&cache), None);
    let recorder = Rc::new(RefCell::new(Vec::new()));

    if dispatch_failure {
        engine.register_client(
            DataClientAdapter::new(
                client_id,
                Some(first.venue),
                true,
                true,
                Box::new(FailingRequestDataClient::new(
                    client_id,
                    Some(first.venue),
                    "secret cause",
                )),
            ),
            None,
        );
    } else {
        register_mock_client(
            Rc::new(RefCell::new(VirtualClock::new())),
            Rc::clone(&cache),
            client_id,
            first.venue,
            None,
            &recorder,
            &mut engine,
        );
    }

    let directory = CatalogTempDir::new("continuous-segment-failure");
    let mut catalog = ParquetDataCatalog::builder()
        .uri(directory.path())
        .build()
        .unwrap();

    let cached = [
        make_trade(first, "100.00", 1, "cached-1", 1),
        make_trade(first, "101.00", 1, "cached-2", 2),
    ];
    let path = catalog
        .write_to_parquet(
            &cached,
            Some(UnixNanos::from(0)),
            Some(UnixNanos::from(if read_failure { 9 } else { 5 })),
            None,
        )
        .unwrap();

    let expected_reason = if read_failure {
        std::fs::write(directory.path().join(path), b"invalid parquet").unwrap();
        let query = CatalogQuery::new(NautilusDataType::TradeTick)
            .with_identifiers(Some(vec![first.to_string()]))
            .with_range(Some(UnixNanos::from(0)), Some(UnixNanos::from(9)));
        CatalogReader::query_batch(&mut catalog, &query)
            .unwrap_err()
            .to_string()
    } else if dispatch_failure {
        format!("Data client {client_id} request failed")
    } else {
        "source unavailable".to_owned()
    };

    engine.register_catalog(Box::new(catalog), None);
    let root = UUID4::new();
    let params = Some(params_from_json(json!({
        "continuous_future_adjustment_mode": "BACKWARD_SPREAD",
        "continuous_future_transitions": [{"transition_time_ns": 10, "pre_instrument_id": first.to_string(), "post_instrument_id": second.to_string(), "pre_price": "100.00", "post_price": "110.00"}]
    })));
    let (handler, saver) = get_typed_message_saving_handler::<DataResponseEnvelope>(None);
    msgbus::register_response_handler(&root, handler);
    engine
        .execute_request(RequestCommand::Bars(RequestBars::new(
            BarType::from("ES.GLBX-2-TICK-LAST-INTERNAL"),
            Some(UnixNanos::from(0).to_datetime_utc()),
            Some(UnixNanos::from(9).to_datetime_utc()),
            None,
            Some(client_id),
            root,
            UnixNanos::from(0),
            params,
        )))
        .unwrap();

    if !read_failure && !dispatch_failure {
        let child = recorded_trades_request(&recorder, 0);
        assert!(saver.get_messages().is_empty());
        engine.request_failed(DataRequestFailed {
            request_id: child.request_id,
            reason: expected_reason.clone(),
            response: None,
        });
    }

    let replies = saver.get_messages();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].correlation_id(), &root);
    assert!(replies[0].completed());
    assert_eq!(replies[0].failure_reason(), Some(expected_reason.as_str()));
    assert!(replies[0].response().is_none());
    assert_eq!(engine.request_pipeline_count(), 0);
    assert_eq!(
        cache.borrow().trade(&first),
        if read_failure { None } else { Some(&cached[1]) }
    );
    assert!(
        msgbus::get_message_bus()
            .borrow()
            .get_response_handler(&root)
            .is_none()
    );
}
