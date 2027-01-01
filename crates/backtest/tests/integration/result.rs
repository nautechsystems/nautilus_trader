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

#[path = "../common/result.rs"]
mod fixtures;

use std::collections::BTreeMap;

use ahash::AHashMap;
use nautilus_backtest::result::{BacktestResult, CanonicalBacktestResult};
use nautilus_core::{UUID4, UnixNanos};
use rstest::rstest;
use serde_json::{Value, json};

use self::fixtures::test_document;

fn canonical_from_document(document: &Value) -> CanonicalBacktestResult {
    CanonicalBacktestResult::from_slice(&serde_json::to_vec(document).unwrap()).unwrap()
}

#[rstest]
fn test_backtest_result_serializes_to_json() {
    let instance_id = UUID4::from("11111111-1111-4111-8111-111111111111");
    let run_id = UUID4::from("22222222-2222-4222-8222-222222222222");
    let mut summary = AHashMap::new();
    summary.insert("PnL (total)".to_string(), "10.00 USD".to_string());
    let mut usd_pnls = AHashMap::new();
    usd_pnls.insert("Returns Volatility (252 days)".to_string(), 1.25);
    let mut stats_pnls = AHashMap::new();
    stats_pnls.insert("USD".to_string(), usd_pnls);
    let mut stats_returns = AHashMap::new();
    stats_returns.insert("Sharpe Ratio (252 days)".to_string(), 0.75);
    let mut stats_general = AHashMap::new();
    stats_general.insert("Long Ratio".to_string(), 1.0);

    let result = BacktestResult {
        trader_id: "TRADER-001".to_string(),
        machine_id: "machine-1".to_string(),
        instance_id,
        run_config_id: Some("config-1".to_string()),
        run_id: Some(run_id),
        run_started: Some(UnixNanos::new(1)),
        run_finished: Some(UnixNanos::new(2)),
        backtest_start: Some(UnixNanos::new(3)),
        backtest_end: Some(UnixNanos::new(4)),
        elapsed_time_secs: 1.5,
        iterations: 10,
        total_events: 20,
        total_orders: 2,
        total_positions: 1,
        summary,
        stats_pnls,
        stats_returns,
        stats_general,
        returns_series: BTreeMap::from([(UnixNanos::new(3), 0.25)]),
    };

    let value = serde_json::to_value(&result).unwrap();

    assert_eq!(value["trader_id"], json!("TRADER-001"));
    assert_eq!(value["machine_id"], json!("machine-1"));
    assert_eq!(value["instance_id"], json!(instance_id.to_string()));
    assert_eq!(value["run_id"], json!(run_id.to_string()));
    assert_eq!(value["run_started"], json!(1));
    assert_eq!(value["backtest_end"], json!(4));
    assert_eq!(value["elapsed_time_secs"], json!(1.5));
    assert_eq!(value["iterations"], json!(10));
    assert_eq!(value["summary"]["PnL (total)"], json!("10.00 USD"));
    assert_eq!(
        value["stats_pnls"]["USD"]["Returns Volatility (252 days)"],
        json!(1.25)
    );
    assert_eq!(
        value["stats_returns"]["Sharpe Ratio (252 days)"],
        json!(0.75)
    );
    assert_eq!(value["stats_general"]["Long Ratio"], json!(1.0));
    assert_eq!(value["returns_series"]["3"], json!(0.25));
}

#[rstest]
fn test_canonical_result_reports_first_divergence_with_escaped_pointer() {
    let mut expected_document = test_document();
    expected_document["summary"] = json!({"order/price~open": "1.00000"});
    let mut actual_document = expected_document.clone();
    actual_document["summary"]["order/price~open"] = json!("1.00001");
    let expected = canonical_from_document(&expected_document);
    let actual = canonical_from_document(&actual_document);

    let divergence = expected.first_divergence(&actual).unwrap();

    assert_eq!(divergence.path, "/summary/order~1price~0open");
    assert_eq!(divergence.expected, Some(json!("1.00000")));
    assert_eq!(divergence.actual, Some(json!("1.00001")));
}

#[rstest]
#[case::missing_record(
    json!([{"trade_id": "trade-1"}]),
    json!([]),
    "/fills/0",
    Some(json!({"trade_id": "trade-1"})),
    None
)]
#[case::extra_record(
    json!([{"trade_id": "trade-1"}]),
    json!([{"trade_id": "trade-1"}, {"trade_id": "trade-2"}]),
    "/fills/1",
    None,
    Some(json!({"trade_id": "trade-2"}))
)]
#[case::missing_field(
    json!([{"last_px": "1.00000", "trade_id": "trade-1"}]),
    json!([{"trade_id": "trade-1"}]),
    "/fills/0/last_px",
    Some(json!("1.00000")),
    None
)]
#[case::extra_field_before_changed_field(
    json!([{"last_qty": "1", "trade_id": "trade-1"}]),
    json!([{"last_px": "1.00000", "last_qty": "2", "trade_id": "trade-1"}]),
    "/fills/0/last_px",
    None,
    Some(json!("1.00000"))
)]
fn test_canonical_result_reports_first_record_divergence(
    #[case] expected_fills: Value,
    #[case] actual_fills: Value,
    #[case] path: &str,
    #[case] expected_value: Option<Value>,
    #[case] actual_value: Option<Value>,
) {
    let mut expected_document = test_document();
    expected_document["fills"] = expected_fills;
    let mut actual_document = test_document();
    actual_document["fills"] = actual_fills;
    let expected = canonical_from_document(&expected_document);
    let actual = canonical_from_document(&actual_document);

    let divergence = expected.first_divergence(&actual).unwrap();

    assert_eq!(divergence.path, path);
    assert_eq!(divergence.expected, expected_value);
    assert_eq!(divergence.actual, actual_value);
}

#[rstest]
fn test_canonical_result_rejects_non_canonical_bytes() {
    let document = test_document();
    let canonical = serde_json::to_vec(&document).unwrap();
    let pretty = serde_json::to_vec_pretty(&document).unwrap();

    let result = CanonicalBacktestResult::from_slice(&canonical).unwrap();
    let error = CanonicalBacktestResult::from_slice(&pretty).unwrap_err();

    assert_eq!(result.as_value(), &document);
    assert_eq!(
        error.to_string(),
        "canonical backtest result bytes do not use the canonical encoding"
    );
}

#[rstest]
fn test_canonical_result_rejects_wrong_schema() {
    let mut document = test_document();
    document["schema"] = json!("nautilus-backtest-result/v2");

    let error =
        CanonicalBacktestResult::from_slice(&serde_json::to_vec(&document).unwrap()).unwrap_err();

    assert_eq!(
        error.to_string(),
        "unsupported canonical backtest result schema"
    );
}

#[rstest]
fn test_canonical_result_rejects_non_v1_fields() {
    let mut document = test_document();
    document["unexpected"] = Value::Null;

    let error =
        CanonicalBacktestResult::from_slice(&serde_json::to_vec(&document).unwrap()).unwrap_err();

    assert_eq!(
        error.to_string(),
        "canonical result fields do not match the version 1 schema"
    );
}

#[rstest]
fn test_canonical_result_rejects_non_v1_numeric_encoding() {
    let mut document = test_document();
    document["run"]["iterations"] = json!(1);

    let error =
        CanonicalBacktestResult::from_slice(&serde_json::to_vec(&document).unwrap()).unwrap_err();

    assert_eq!(
        error.to_string(),
        "canonical run field 'iterations' must be a decimal string"
    );
}

#[rstest]
fn test_canonical_result_rejects_non_v1_collection_order() {
    let mut document = test_document();
    document["components"]["actor_ids"] = json!(["ACTOR-002", "ACTOR-001"]);

    let error =
        CanonicalBacktestResult::from_slice(&serde_json::to_vec(&document).unwrap()).unwrap_err();

    assert_eq!(
        error.to_string(),
        "canonical backtest result violates the version 1 encoding rules"
    );
}

#[rstest]
fn test_canonical_result_digest_covers_exact_bytes() {
    let first = canonical_from_document(&test_document());
    let mut changed_document = test_document();
    changed_document["run"]["iterations"] = json!("2");
    let changed = canonical_from_document(&changed_document);

    let digest = first.digest().unwrap();
    let changed_digest = changed.digest().unwrap();

    assert_eq!(digest.len(), "blake3:".len() + 64);
    assert!(digest.starts_with("blake3:"));
    assert_ne!(digest, changed_digest);
}
