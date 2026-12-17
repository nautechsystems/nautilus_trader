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

//! Benchmarks for buffered, visitor-based, and exact raw-token decimal deserialization.

use std::{hint::black_box, str::FromStr};

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use nautilus_core::serialization::{
    decimal, deserialize_decimal, deserialize_decimal_token_borrowed,
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::{Deserialize, Deserializer, de::Error};

/// Old approach: allocates intermediate `serde_json::Value`.
fn deserialize_old<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Decimal, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::String(s) => if s.contains('e') || s.contains('E') {
            Decimal::from_scientific(&s)
        } else {
            Decimal::from_str(&s)
        }
        .map_err(D::Error::custom),
        serde_json::Value::Number(n) => n
            .as_i64()
            .map(Decimal::from)
            .or_else(|| n.as_f64().and_then(|f| Decimal::try_from(f).ok()))
            .ok_or_else(|| D::Error::custom("invalid number")),
        serde_json::Value::Null => Ok(Decimal::ZERO),
        _ => Err(D::Error::custom("expected decimal")),
    }
}

#[allow(dead_code)]
#[derive(Deserialize)]
struct Old {
    #[serde(deserialize_with = "deserialize_old")]
    v: Decimal,
}

#[allow(dead_code)]
#[derive(Deserialize)]
struct New {
    #[serde(deserialize_with = "nautilus_core::serialization::deserialize_decimal")]
    v: Decimal,
}

fn bench_decimal_types(c: &mut Criterion) {
    let mut group = c.benchmark_group("decimal");

    let cases = [
        ("string", r#"{"v":"123.456789012345678"}"#),
        ("integer", r#"{"v":123456789}"#),
        ("float", r#"{"v":123.456}"#),
        ("scientific", r#"{"v":"1.5e-8"}"#),
        ("null", r#"{"v":null}"#),
    ];

    for (name, json) in cases {
        group.bench_with_input(BenchmarkId::new("old", name), &json, |b, j| {
            b.iter(|| serde_json::from_str::<Old>(j).unwrap());
        });

        group.bench_with_input(BenchmarkId::new("new", name), &json, |b, j| {
            b.iter(|| serde_json::from_str::<New>(j).unwrap());
        });
    }

    group.finish();
}

fn bench_scientific_decimal(c: &mut Criterion) {
    let mut group = c.benchmark_group("decimal_scientific");

    for (name, input, expected) in [
        (
            "exact",
            "0.12345678901234567890123456789e1",
            dec!(1.2345678901234567890123456789),
        ),
        (
            "scale_limit",
            "1.234567890123456789012345678912345e-1",
            dec!(0.1234567890123456789012345679),
        ),
        (
            "mantissa_limit",
            "800000000000000000000000000049e-29",
            dec!(8),
        ),
        (
            "positive_exponent",
            "0.123456789012345678901234567849e28",
            dec!(1234567890123456789012345678.5),
        ),
    ] {
        let quoted = serde_json::to_string(input).unwrap();
        let visitor =
            |s: &str| deserialize_decimal(&mut serde_json::Deserializer::from_str(s)).unwrap();

        let token = |s: &str| {
            deserialize_decimal_token_borrowed(&mut serde_json::Deserializer::from_str(s)).unwrap()
        };

        assert_eq!(visitor(&quoted), expected);
        assert_eq!(token(input), expected);
        group.bench_with_input(BenchmarkId::new("visitor", name), &quoted, |b, json| {
            b.iter(|| visitor(black_box(json)));
        });

        group.bench_with_input(BenchmarkId::new("token", name), input, |b, json| {
            b.iter(|| token(black_box(json)));
        });
    }

    group.finish();
}

fn bench_realistic_batch(c: &mut Criterion) {
    #[allow(dead_code)]
    #[derive(Deserialize)]
    struct TickOld {
        #[serde(deserialize_with = "deserialize_old")]
        p: Decimal,
        #[serde(deserialize_with = "deserialize_old")]
        q: Decimal,
    }

    #[allow(dead_code)]
    #[derive(Deserialize)]
    struct TickNew {
        #[serde(deserialize_with = "nautilus_core::serialization::deserialize_decimal")]
        p: Decimal,
        #[serde(deserialize_with = "nautilus_core::serialization::deserialize_decimal")]
        q: Decimal,
    }

    let json: String = format!(
        "[{}]",
        (0..100)
            .map(|i| format!(
                r#"{{"p":"{}.{:08}","q":"{}.{:04}"}}"#,
                50000 + i,
                i * 12_345_678 % 100_000_000,
                (i % 10) + 1,
                i * 1234 % 10000
            ))
            .collect::<Vec<_>>()
            .join(",")
    );

    let mut group = c.benchmark_group("batch_100_ticks");
    group.throughput(Throughput::Elements(100));

    group.bench_function("old", |b| {
        b.iter(|| serde_json::from_str::<Vec<TickOld>>(&json).unwrap());
    });

    group.bench_function("new", |b| {
        b.iter(|| serde_json::from_str::<Vec<TickNew>>(&json).unwrap());
    });

    group.finish();
}

fn bench_exact_decimal(c: &mut Criterion) {
    #[derive(Deserialize)]
    struct Exact(#[serde(deserialize_with = "decimal::deserialize_json")] Decimal);

    let cases = [
        ("123456789.123456789", dec!(123456789.123456789)),
        ("0.12345678901234568", dec!(0.12345678901234568)),
        ("9007199254740993", dec!(9007199254740993)),
        ("18446744073709551617", dec!(18446744073709551617)),
        (
            "79228162514264337593543950335",
            dec!(79228162514264337593543950335),
        ),
        (
            "-79228162514264337593543950335",
            dec!(-79228162514264337593543950335),
        ),
        ("1e-28", dec!(0.0000000000000000000000000001)),
        ("10e-29", dec!(0.0000000000000000000000000001)),
    ];

    let mut group = c.benchmark_group("decimal_exact");

    for (token, expected) in cases {
        let quoted = serde_json::to_string(token).unwrap();
        for (representation, json) in [("quoted", quoted.as_str()), ("unquoted", token)] {
            assert_eq!(serde_json::from_str::<Exact>(json).unwrap().0, expected);
            group.bench_with_input(BenchmarkId::new(representation, token), json, |b, json| {
                b.iter(|| serde_json::from_str::<Exact>(black_box(json)).unwrap());
            });
        }
    }

    group.finish();
}

#[derive(Deserialize)]
struct Tick {
    #[serde(deserialize_with = "nautilus_core::serialization::deserialize_decimal_token_borrowed")]
    p: Decimal,
    #[serde(deserialize_with = "nautilus_core::serialization::deserialize_decimal_token_borrowed")]
    q: Decimal,
}

fn bench_decimal_tokens(c: &mut Criterion) {
    let mut group = c.benchmark_group("core_decimal_tokens");

    let cases = [
        ("quoted", r#"{"p":"50000.12340000","q":"0.00001000"}"#),
        ("unquoted", r#"{"p":50000.12340000,"q":0.00001000}"#),
        ("escaped", r#"{"p":"50000.\u00312340000","q":"0.00001000"}"#),
    ];

    for (name, json) in cases {
        let tick: Tick = serde_json::from_str(json).unwrap();
        assert_eq!(tick.p, dec!(50000.1234));
        assert_eq!(tick.q, dec!(0.00001));
        group.bench_with_input(BenchmarkId::from_parameter(name), json, |b, json| {
            b.iter(|| {
                let tick: Tick = serde_json::from_str(black_box(json)).unwrap();
                black_box((tick.p, tick.q))
            });
        });
    }

    let json = format!("[{}]", [cases[0].1; 100].join(","));
    let ticks: Vec<Tick> = serde_json::from_str(&json).unwrap();
    assert_eq!(ticks.len(), 100);
    assert!(
        ticks
            .iter()
            .all(|tick| tick.p == dec!(50000.1234) && tick.q == dec!(0.00001))
    );
    group.throughput(Throughput::Elements(100));
    group.bench_function("batch_100", |b| {
        b.iter(|| black_box(serde_json::from_str::<Vec<Tick>>(black_box(&json)).unwrap()));
    });

    group.finish();
}

// Control: the Decimal parser is unchanged by the raw JSON token optimization.
fn bench_decimal_parse_control(c: &mut Criterion) {
    let input = "1234567890123456789.12";
    assert_eq!(decimal::parse(input).unwrap(), dec!(1234567890123456789.12));
    c.bench_function("decimal_parse_control/long_fraction", |b| {
        b.iter(|| black_box(decimal::parse(black_box(input)).unwrap()));
    });
}

criterion_group!(
    benches,
    bench_decimal_types,
    bench_scientific_decimal,
    bench_realistic_batch,
    bench_exact_decimal,
    bench_decimal_tokens,
    bench_decimal_parse_control
);
criterion_main!(benches);
