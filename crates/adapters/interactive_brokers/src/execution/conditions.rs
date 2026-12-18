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

//! Order conditions implementation for Interactive Brokers conditional orders.

use std::str::FromStr;

use anyhow::Context;
use ibapi::{
    contracts::SecurityType,
    orders::{
        OrderCondition,
        conditions::{
            ExecutionCondition, MarginCondition, PercentChangeCondition, PriceCondition,
            TimeCondition, VolumeCondition,
        },
    },
};
use jiff::tz::AmbiguousOffset;
use nautilus_core::datetime::get_timezone;
use serde_json::Value;
use time::OffsetDateTime;

use super::parse::parse_execution_time;
use crate::common::enums::{
    IbConditionConjunction, IbConditionKind, IbSecurityType, IbTriggerMethod,
};

/// Create IB order conditions from a list of condition dictionaries.
///
/// # Errors
///
/// Returns an error if `conditions_data` is not an array or if any condition is invalid.
pub fn create_ib_conditions(conditions_data: &Value) -> anyhow::Result<Vec<OrderCondition>> {
    let conditions_array = conditions_data
        .as_array()
        .context("Conditions must be an array")?;

    let mut conditions = Vec::new();

    for condition_dict in conditions_array {
        let condition_type = json_str(condition_dict, "type")?.context("Missing condition type")?;
        let condition_kind = IbConditionKind::from_str(condition_type)
            .map_err(|_| anyhow::anyhow!("Unknown IB condition type: {condition_type}"))?;

        // Get conjunction (default to "and" = true)
        let conjunction = json_str(condition_dict, "conjunction")?
            .map(IbConditionConjunction::from_str)
            .transpose()?
            .unwrap_or(IbConditionConjunction::And);
        let is_conjunction = conjunction.is_conjunction();

        let fields: &[&str] = match condition_kind {
            IbConditionKind::Price => &["conId", "exchange", "price", "isMore", "triggerMethod"],
            IbConditionKind::Time => &["time", "isMore"],
            IbConditionKind::Margin => &["percent", "isMore"],
            IbConditionKind::Execution => &["symbol", "secType", "exchange"],
            IbConditionKind::Volume => &["conId", "exchange", "volume", "isMore"],
            IbConditionKind::PercentChange => &["conId", "exchange", "changePercent", "isMore"],
        };

        if let Some(key) = condition_dict.as_object().and_then(|dict| {
            dict.keys().find(|key| {
                !matches!(key.as_str(), "type" | "conjunction") && !fields.contains(&key.as_str())
            })
        }) {
            anyhow::bail!("Unknown field `{key}` in IB {condition_type} condition");
        }
        let required = |key: &str| format!("IB {condition_type} condition requires `{key}`");

        let condition = match condition_kind {
            IbConditionKind::Price => {
                let con_id =
                    json_i32(condition_dict, "conId")?.with_context(|| required("conId"))?;
                let exchange = json_str(condition_dict, "exchange")?.unwrap_or("SMART");
                let price =
                    json_f64(condition_dict, "price")?.with_context(|| required("price"))?;
                let is_more = json_bool(condition_dict, "isMore")?.unwrap_or(true);
                let trigger_method = json_i32(condition_dict, "triggerMethod")?.unwrap_or(0);

                let builder = PriceCondition::builder(con_id, exchange);
                let mut builder = if is_more {
                    builder.greater_than(price)
                } else {
                    builder.less_than(price)
                };

                builder = builder.trigger_method(
                    IbTriggerMethod::try_from(trigger_method)?.ibapi_trigger_method(),
                );
                builder = builder.conjunction(is_conjunction);
                OrderCondition::Price(builder.build())
            }
            IbConditionKind::Time => {
                let time = json_str(condition_dict, "time")?.with_context(|| required("time"))?;
                let time = parse_time_condition(time)?;
                let is_more = json_bool(condition_dict, "isMore")?.unwrap_or(true);

                let builder = TimeCondition::builder();
                let mut builder = if is_more {
                    builder.greater_than(time)
                } else {
                    builder.less_than(time)
                };

                builder = builder.conjunction(is_conjunction);
                OrderCondition::Time(builder.build())
            }
            IbConditionKind::Margin => {
                let percent =
                    json_i32(condition_dict, "percent")?.with_context(|| required("percent"))?;
                let is_more = json_bool(condition_dict, "isMore")?.unwrap_or(true);

                let builder = MarginCondition::builder();
                let mut builder = if is_more {
                    builder.greater_than(percent)
                } else {
                    builder.less_than(percent)
                };

                builder = builder.conjunction(is_conjunction);
                OrderCondition::Margin(builder.build())
            }
            IbConditionKind::Execution => {
                let symbol =
                    json_str(condition_dict, "symbol")?.with_context(|| required("symbol"))?;
                let sec_type = json_str(condition_dict, "secType")?.unwrap_or("STK");
                let sec_type = match IbSecurityType::from_str(sec_type) {
                    Ok(sec_type) => sec_type.ibapi_security_type(),
                    Err(_) => sec_type.parse::<SecurityType>()?,
                };
                let exchange = json_str(condition_dict, "exchange")?.unwrap_or("SMART");

                let mut builder = ExecutionCondition::builder(symbol, sec_type, exchange);
                builder = builder.conjunction(is_conjunction);
                OrderCondition::Execution(builder.build())
            }
            IbConditionKind::Volume => {
                let con_id =
                    json_i32(condition_dict, "conId")?.with_context(|| required("conId"))?;
                let exchange = json_str(condition_dict, "exchange")?.unwrap_or("SMART");
                let volume =
                    json_i32(condition_dict, "volume")?.with_context(|| required("volume"))?;
                let is_more = json_bool(condition_dict, "isMore")?.unwrap_or(true);

                let builder = VolumeCondition::builder(con_id, exchange);
                let mut builder = if is_more {
                    builder.greater_than(volume)
                } else {
                    builder.less_than(volume)
                };

                builder = builder.conjunction(is_conjunction);
                OrderCondition::Volume(builder.build())
            }
            IbConditionKind::PercentChange => {
                let con_id =
                    json_i32(condition_dict, "conId")?.with_context(|| required("conId"))?;
                let exchange = json_str(condition_dict, "exchange")?.unwrap_or("SMART");
                let change_percent = json_f64(condition_dict, "changePercent")?
                    .with_context(|| required("changePercent"))?;
                let is_more = json_bool(condition_dict, "isMore")?.unwrap_or(true);

                let builder = PercentChangeCondition::builder(con_id, exchange);
                let mut builder = if is_more {
                    builder.greater_than(change_percent)
                } else {
                    builder.less_than(change_percent)
                };

                builder = builder.conjunction(is_conjunction);
                OrderCondition::PercentChange(builder.build())
            }
        };

        conditions.push(condition);
    }

    Ok(conditions)
}

// Reads `YYYYMMDD-HH:MM:SS` as UTC or `YYYYMMDD HH:MM:SS <zone>`. A zone-less spaced time is
// refused: TWS reads it in its login zone, not the instrument's, and the library sends UTC. A
// local time a zone skips at a spring-forward change is refused; one it repeats at a fall-back
// change reads as the earlier instant
fn parse_time_condition(time: &str) -> anyhow::Result<OffsetDateTime> {
    let fields: Vec<&str> = time.split(' ').collect();
    match fields.as_slice() {
        [_] => {}
        [date, ..] if date.contains('-') => {
            anyhow::bail!(
                "IB time condition `{time}` has an unsupported form; {TIME_CONDITION_FORMS}"
            );
        }
        [_, _] | [_, _, ""] => {
            anyhow::bail!("IB time condition `{time}` has no zone; {TIME_CONDITION_FORMS}");
        }
        [date, clock, zone] => {
            if skipped_local_time(&format!("{date} {clock}"), zone) {
                anyhow::bail!(
                    "IB time condition `{time}` names a local time that `{zone}` skips when its clocks go forward; give a time outside that gap, or the UTC time as `YYYYMMDD-HH:MM:SS`"
                );
            }
        }
        _ => {
            anyhow::bail!(
                "IB time condition `{time}` has an unsupported form; {TIME_CONDITION_FORMS}"
            );
        }
    }
    let nanos = parse_execution_time(time)
        .with_context(|| format!("Invalid IB time condition `{time}`; {TIME_CONDITION_FORMS}"))?;

    OffsetDateTime::from_unix_timestamp_nanos(i128::from(nanos.as_u64()))
        .with_context(|| format!("IB time condition `{time}` is out of range"))
}

// Whether `zone` skips the local time `date_clock` (`YYYYMMDD HH:MM:SS`); false when either does
// not parse, which the full parse then reports
fn skipped_local_time(date_clock: &str, zone: &str) -> bool {
    let (Ok(local), Ok(zone)) = (
        jiff::civil::DateTime::strptime("%Y%m%d %H:%M:%S", date_clock),
        get_timezone(zone),
    ) else {
        return false;
    };
    matches!(
        zone.to_ambiguous_timestamp(local).offset(),
        AmbiguousOffset::Gap { .. }
    )
}

const TIME_CONDITION_FORMS: &str = "write it as `YYYYMMDD-HH:MM:SS` in UTC, such as `20250315-13:30:00`, or as `YYYYMMDD HH:MM:SS <zone>` with an IANA zone name, such as `20250315 09:30:00 US/Eastern`";

// A field that is present must have its type: read as absent, it would take a default that
// can make the condition true at once or drop it
fn json_str<'a>(value: &'a Value, key: &str) -> anyhow::Result<Option<&'a str>> {
    json_field(value, key, "a string", Value::as_str)
}

fn json_i32(value: &Value, key: &str) -> anyhow::Result<Option<i32>> {
    json_field(value, key, "an integer", Value::as_i64)?
        .map(|integer| {
            i32::try_from(integer).map_err(|_| {
                anyhow::anyhow!("IB condition field `{key}` is out of range: {integer}")
            })
        })
        .transpose()
}

fn json_f64(value: &Value, key: &str) -> anyhow::Result<Option<f64>> {
    json_field(value, key, "a number", Value::as_f64)
}

fn json_bool(value: &Value, key: &str) -> anyhow::Result<Option<bool>> {
    json_field(value, key, "a boolean", Value::as_bool)
}

fn json_field<'a, T>(
    value: &'a Value,
    key: &str,
    expected: &str,
    read: impl Fn(&'a Value) -> Option<T>,
) -> anyhow::Result<Option<T>> {
    value
        .get(key)
        .map(|field| {
            read(field).with_context(|| {
                format!("IB condition field `{key}` must be {expected}, was {field}")
            })
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use ibapi::orders::OrderCondition;
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn test_create_conditions_from_json() {
        let conditions_json = serde_json::json!([
            {
                "type": "price",
                "conId": 265_598,
                "exchange": "SMART",
                "isMore": true,
                "price": 250.0,
                "triggerMethod": 0,
                "conjunction": "and",
            },
            {
                "type": "time",
                "time": "20250315-09:30:00",
                "isMore": true,
                "conjunction": "or",
            },
        ]);

        let conditions = create_ib_conditions(&conditions_json).unwrap();
        assert_eq!(conditions.len(), 2);
        assert_eq!(conditions[0].condition_type(), 1); // Price condition type
        assert_eq!(conditions[1].condition_type(), 3); // Time condition type
        assert!(conditions[0].is_conjunction()); // "and"
        assert!(!conditions[1].is_conjunction()); // "or"
    }

    #[rstest]
    #[case::utc_hyphen("20250315-09:30:00", "20250315 09:30:00 UTC")]
    #[case::utc_name("20250315 09:30:00 UTC", "20250315 09:30:00 UTC")]
    #[case::eastern_standard("20251230 14:30:00 US/Eastern", "20251230 19:30:00 UTC")]
    #[case::eastern_daylight("20250715 14:30:00 US/Eastern", "20250715 18:30:00 UTC")]
    #[case::eastern_fold_earlier("20251102 01:30:00 US/Eastern", "20251102 05:30:00 UTC")]
    #[case::est_fixed("20250715 14:30:00 EST", "20250715 19:30:00 UTC")]
    fn test_create_time_condition_sends_utc(#[case] time: &str, #[case] expected: &str) {
        let conditions_json = serde_json::json!([
            {"type": "time", "time": time, "isMore": false, "conjunction": "or"}
        ]);

        let conditions = create_ib_conditions(&conditions_json).unwrap();

        let [OrderCondition::Time(condition)] = conditions.as_slice() else {
            panic!("unexpected conditions: {conditions:?}");
        };
        assert_eq!(condition.time, expected);
        assert!(!condition.is_more);
        assert!(!condition.is_conjunction);
    }

    #[rstest]
    fn test_create_execution_condition_from_json() {
        let conditions_json = serde_json::json!([
            {
                "type": "execution",
                "symbol": "MSFT",
                "secType": "STK",
                "exchange": "SMART",
                "conjunction": "or",
            }
        ]);

        let conditions = create_ib_conditions(&conditions_json).unwrap();
        assert_eq!(conditions.len(), 1);

        match &conditions[0] {
            OrderCondition::Execution(condition) => {
                assert_eq!(condition.symbol, "MSFT");
                assert_eq!(condition.security_type, Some(SecurityType::Stock));
                assert_eq!(condition.exchange, "SMART");
                assert!(!condition.is_conjunction);
            }
            other => panic!("unexpected condition: {other:?}"),
        }
    }

    #[rstest]
    fn test_create_percent_change_condition_from_json() {
        let conditions_json = serde_json::json!([
            {
                "type": "percent_change",
                "conId": 123,
                "exchange": "NASDAQ",
                "changePercent": 2.5,
                "isMore": false,
                "conjunction": "and",
            }
        ]);

        let conditions = create_ib_conditions(&conditions_json).unwrap();
        assert_eq!(conditions.len(), 1);

        match &conditions[0] {
            OrderCondition::PercentChange(condition) => {
                assert_eq!(condition.contract_id, 123);
                assert_eq!(condition.exchange, "NASDAQ");
                assert_eq!(condition.percent, 2.5);
                assert!(!condition.is_more);
                assert!(condition.is_conjunction);
            }
            other => panic!("unexpected condition: {other:?}"),
        }
    }

    // A condition IB never receives would leave the order working unconditionally
    #[rstest]
    #[case::unknown_type(
        serde_json::json!({"type": "price_condition", "price": 250.0}),
        "Unknown IB condition type: price_condition"
    )]
    #[case::string_price(
        serde_json::json!({"type": "price", "conId": 265_598, "price": "250"}),
        "IB condition field `price` must be a number, was \"250\""
    )]
    #[case::string_is_more(
        serde_json::json!({"type": "margin", "percent": 25, "isMore": "false"}),
        "IB condition field `isMore` must be a boolean, was \"false\""
    )]
    #[case::fractional_volume(
        serde_json::json!({"type": "volume", "conId": 1, "volume": 10.5}),
        "IB condition field `volume` must be an integer, was 10.5"
    )]
    #[case::out_of_range_con_id(
        serde_json::json!({"type": "price", "conId": 4_294_967_296_i64, "price": 250.0}),
        "IB condition field `conId` is out of range: 4294967296"
    )]
    #[case::numeric_exchange(
        serde_json::json!({"type": "price", "conId": 1, "exchange": 7, "price": 250.0}),
        "IB condition field `exchange` must be a string, was 7"
    )]
    #[case::misspelled_price(
        serde_json::json!({"type": "price", "conId": 265_598, "exchange": "SMART", "px": 150}),
        "Unknown field `px` in IB price condition"
    )]
    #[case::missing_price(
        serde_json::json!({"type": "price", "conId": 265_598}),
        "IB price condition requires `price`"
    )]
    #[case::missing_price_con_id(
        serde_json::json!({"type": "price", "price": 250.0}),
        "IB price condition requires `conId`"
    )]
    #[case::missing_time(
        serde_json::json!({"type": "time", "isMore": true}),
        "IB time condition requires `time`"
    )]
    #[case::zoneless_time(
        serde_json::json!({"type": "time", "time": "20250315 09:30:00"}),
        "IB time condition `20250315 09:30:00` has no zone; write it as `YYYYMMDD-HH:MM:SS` in UTC, such as `20250315-13:30:00`, or as `YYYYMMDD HH:MM:SS <zone>` with an IANA zone name, such as `20250315 09:30:00 US/Eastern`"
    )]
    #[case::trailing_space_time(
        serde_json::json!({"type": "time", "time": "20250315 09:30:00 "}),
        "IB time condition `20250315 09:30:00 ` has no zone; write it as `YYYYMMDD-HH:MM:SS` in UTC, such as `20250315-13:30:00`, or as `YYYYMMDD HH:MM:SS <zone>` with an IANA zone name, such as `20250315 09:30:00 US/Eastern`"
    )]
    #[case::hyphen_with_zone_time(
        serde_json::json!({"type": "time", "time": "20250315-09:30:00 UTC"}),
        "IB time condition `20250315-09:30:00 UTC` has an unsupported form; write it as `YYYYMMDD-HH:MM:SS` in UTC, such as `20250315-13:30:00`, or as `YYYYMMDD HH:MM:SS <zone>` with an IANA zone name, such as `20250315 09:30:00 US/Eastern`"
    )]
    #[case::extra_field_time(
        serde_json::json!({"type": "time", "time": "20250315 09:30:00 US/Eastern x"}),
        "IB time condition `20250315 09:30:00 US/Eastern x` has an unsupported form; write it as `YYYYMMDD-HH:MM:SS` in UTC, such as `20250315-13:30:00`, or as `YYYYMMDD HH:MM:SS <zone>` with an IANA zone name, such as `20250315 09:30:00 US/Eastern`"
    )]
    #[case::spring_forward_gap_time(
        serde_json::json!({"type": "time", "time": "20250309 02:30:00 US/Eastern"}),
        "IB time condition `20250309 02:30:00 US/Eastern` names a local time that `US/Eastern` skips when its clocks go forward; give a time outside that gap, or the UTC time as `YYYYMMDD-HH:MM:SS`"
    )]
    #[case::unknown_zone_time(
        serde_json::json!({"type": "time", "time": "20250315 09:30:00 Nowhere/Land"}),
        "Invalid IB time condition `20250315 09:30:00 Nowhere/Land`; write it as `YYYYMMDD-HH:MM:SS` in UTC, such as `20250315-13:30:00`, or as `YYYYMMDD HH:MM:SS <zone>` with an IANA zone name, such as `20250315 09:30:00 US/Eastern`"
    )]
    #[case::missing_percent(
        serde_json::json!({"type": "margin", "isMore": false}),
        "IB margin condition requires `percent`"
    )]
    #[case::missing_volume(
        serde_json::json!({"type": "volume", "conId": 1}),
        "IB volume condition requires `volume`"
    )]
    #[case::missing_change_percent(
        serde_json::json!({"type": "percent_change", "conId": 1}),
        "IB percent_change condition requires `changePercent`"
    )]
    #[case::missing_percent_change_con_id(
        serde_json::json!({"type": "percent_change", "changePercent": 2.5}),
        "IB percent_change condition requires `conId`"
    )]
    #[case::execution_with_price(
        serde_json::json!({"type": "execution", "symbol": "MSFT", "price": 1.0}),
        "Unknown field `price` in IB execution condition"
    )]
    fn test_create_conditions_rejects_invalid_condition(
        #[case] condition: serde_json::Value,
        #[case] expected: &str,
    ) {
        let conditions_json = serde_json::json!([
            {
                "type": "margin",
                "percent": 25,
                "isMore": true,
            },
            condition,
        ]);

        let error = create_ib_conditions(&conditions_json).unwrap_err();

        assert_eq!(error.to_string(), expected);
    }

    #[rstest]
    fn test_create_conditions_rejects_non_array_json() {
        let conditions_json = serde_json::json!({
            "type": "price",
            "price": 123.0,
        });

        let result = create_ib_conditions(&conditions_json);
        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err().to_string(),
            "Conditions must be an array"
        );
    }
}
