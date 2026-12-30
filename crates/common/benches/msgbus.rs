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

//! Benchmarks comparing Any-based message handling vs typed message handling.
//!
//! Focus areas:
//! 1. Isolate bus overhead with noop handlers
//! 2. Compare `TopicRouter`<T> vs Any-based routing
//! 3. Test with realistic topic patterns (exact + wildcards)
//! 4. Large message counts for stable timings
//! 5. External egress serialization and typed ingress processing

use std::{
    any::Any,
    hint::black_box,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use bytes::Bytes;
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use nautilus_common::{
    enums::SerializationEncoding,
    messages::execution::{QueryAccount, TradingCommand},
    msgbus::{
        BusMessage, BusPayloadType, Endpoint, Handler, MStr, MessageBus, MessageBusConfig,
        MessageBusExternalEgress, Pattern, Topic, TypedHandler, exact_subscriber_count_quotes,
        get_message_bus, process_external_typed_message, publish_any, publish_quote, register_any,
        send_any, send_any_value, set_message_bus, subscribe_quotes,
        typed_handler::shareable_handler, typed_router::TopicRouter,
    },
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::{
    data::QuoteTick,
    identifiers::{AccountId, ClientId, TraderId},
};
use ustr::Ustr;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct NoopAnyHandler {
    id: Ustr,
}

impl Handler<dyn Any> for NoopAnyHandler {
    fn id(&self) -> Ustr {
        self.id
    }

    fn handle(&self, message: &dyn Any) {
        // Noop - but prevent optimization
        black_box(message);
    }
}

#[derive(Clone)]
struct NoopTypedHandler {
    id: Ustr,
}

impl Handler<QuoteTick> for NoopTypedHandler {
    fn id(&self) -> Ustr {
        self.id
    }

    fn handle(&self, quote: &QuoteTick) {
        black_box(quote);
    }
}

// --
// Counting handlers - minimal work to prevent dead code elimination
// --

struct CountingAnyHandler {
    id: Ustr,
}

impl Handler<dyn Any> for CountingAnyHandler {
    fn id(&self) -> Ustr {
        self.id
    }

    fn handle(&self, message: &dyn Any) {
        let quote = message.downcast_ref::<QuoteTick>().unwrap();
        COUNTER.fetch_add(quote.bid_price.raw() as u64, Ordering::Relaxed);
    }
}

#[derive(Clone)]
struct CountingTypedHandler {
    id: Ustr,
}

impl Handler<QuoteTick> for CountingTypedHandler {
    fn id(&self) -> Ustr {
        self.id
    }

    fn handle(&self, quote: &QuoteTick) {
        COUNTER.fetch_add(quote.bid_price.raw() as u64, Ordering::Relaxed);
    }
}

// --
// Simulate Any-based topic routing (like the old MessageBus.topics)
// --

use std::rc::Rc;

use indexmap::IndexMap;
use nautilus_common::msgbus::{ShareableMessageHandler, matching::is_matching_backtracking};

struct AnyTopicRouter {
    subscriptions: Vec<(MStr<Pattern>, ShareableMessageHandler)>,
    topics: IndexMap<MStr<Topic>, Vec<ShareableMessageHandler>>,
}

impl AnyTopicRouter {
    fn new() -> Self {
        Self {
            subscriptions: Vec::new(),
            topics: IndexMap::new(),
        }
    }

    fn subscribe(&mut self, pattern: MStr<Pattern>, handler: ShareableMessageHandler) {
        // Add to existing matching topics
        for (topic, handlers) in &mut self.topics {
            if is_matching_backtracking(*topic, pattern) {
                handlers.push(handler.clone());
            }
        }

        self.subscriptions.push((pattern, handler));
    }

    fn publish(&mut self, topic: MStr<Topic>, message: &dyn Any) {
        let handlers = self.topics.entry(topic).or_insert_with(|| {
            self.subscriptions
                .iter()
                .filter(|(pattern, _)| is_matching_backtracking(topic, *pattern))
                .map(|(_, handler)| handler.clone())
                .collect()
        });

        for handler in handlers {
            handler.0.handle(message);
        }
    }
}

// --
// Benchmark: Noop handler dispatch overhead
// --

fn bench_noop_dispatch(c: &mut Criterion) {
    let quote = QuoteTick::default();

    let mut group = c.benchmark_group("Noop handler dispatch");
    group.throughput(Throughput::Elements(1));

    group.bench_function("Any-based", |b| {
        let handler = NoopAnyHandler {
            id: Ustr::from("noop"),
        };

        b.iter(|| handler.handle(black_box(&quote as &dyn Any)));
    });

    group.bench_function("Typed", |b| {
        let handler = NoopTypedHandler {
            id: Ustr::from("noop"),
        };

        b.iter(|| handler.handle(black_box(&quote)));
    });

    group.bench_function("Typed via TypedHandler", |b| {
        let handler = TypedHandler::new(NoopTypedHandler {
            id: Ustr::from("noop"),
        });

        b.iter(|| handler.handle(black_box(&quote)));
    });

    group.finish();
}

fn bench_message_bus_dispatch(c: &mut Criterion) {
    set_message_bus(Rc::new(RefCell::new(MessageBus::default())));

    let endpoint: MStr<Endpoint> = "bench.endpoint".into();
    register_any(
        endpoint,
        shareable_handler(Rc::new(NoopAnyHandler {
            id: Ustr::from("endpoint-handler"),
        })),
    );

    let topic: MStr<Topic> = "data.quotes.BINANCE.BTCUSDT".into();
    subscribe_quotes(
        "data.quotes.BINANCE.BTCUSDT".into(),
        TypedHandler::new(NoopTypedHandler {
            id: Ustr::from("quote-handler"),
        }),
        None,
    );

    let quote = QuoteTick::default();
    publish_quote(topic, &quote);

    let mut group = c.benchmark_group("Message bus dispatch");
    group.throughput(Throughput::Elements(1));

    group.bench_function("send_any", |b| {
        b.iter(|| send_any(black_box(endpoint), black_box(&quote as &dyn Any)));
    });

    group.bench_function("send_any_value", |b| {
        b.iter(|| send_any_value(black_box(endpoint), black_box(&quote)));
    });

    group.bench_function("publish_quote", |b| {
        b.iter(|| publish_quote(black_box(topic), black_box(&quote)));
    });

    group.finish();
}

fn bench_external_egress(c: &mut Criterion) {
    let quote = QuoteTick::default();
    let command = trading_command();
    let quote_topic: MStr<Topic> = "data.quotes.SIM.AUDUSD".into();
    let command_topic: MStr<Topic> = "commands.execution.EXTERNAL".into();
    let mut group = c.benchmark_group("Message bus external egress");
    group.throughput(Throughput::Elements(1));

    for (name, encoding) in [
        ("json", SerializationEncoding::Json),
        ("msgpack", SerializationEncoding::MsgPack),
    ] {
        install_external_egress(encoding);
        group.bench_function(BenchmarkId::new("quote", name), |b| {
            b.iter(|| publish_quote(black_box(quote_topic), black_box(&quote)));
        });

        group.bench_function(BenchmarkId::new("trading_command", name), |b| {
            b.iter(|| publish_any(black_box(command_topic), black_box(&command)));
        });
    }

    group.finish();
    reset_message_bus();
}

fn bench_typed_ingress(c: &mut Criterion) {
    reset_message_bus();
    let command = trading_command();

    let messages = [
        (
            "json",
            BusMessage::with_str_topic(
                "commands.execution.EXTERNAL",
                BusPayloadType::TradingCommand,
                Bytes::from(serde_json::to_vec(&command).expect("command must serialize as JSON")),
                SerializationEncoding::Json,
            ),
        ),
        (
            "msgpack",
            BusMessage::with_str_topic(
                "commands.execution.EXTERNAL",
                BusPayloadType::TradingCommand,
                Bytes::from(
                    rmp_serde::to_vec_named(&command)
                        .expect("command must serialize as MessagePack"),
                ),
                SerializationEncoding::MsgPack,
            ),
        ),
    ];

    let mut group = c.benchmark_group("Message bus typed ingress");
    group.throughput(Throughput::Elements(1));
    for (name, message) in &messages {
        group.bench_function(BenchmarkId::new("trading_command", name), |b| {
            let mut processor = |value: &dyn Any, mapping: &serde_json::Value| {
                black_box(value);
                black_box(mapping);
                Ok(())
            };

            b.iter(|| {
                process_external_typed_message(black_box(message), &mut processor)
                    .expect("external command must process");
            });
        });
    }

    group.finish();
    reset_message_bus();
}

fn trading_command() -> TradingCommand {
    TradingCommand::QueryAccount(QueryAccount::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("EXTERNAL")),
        AccountId::from("SIM-001"),
        UUID4::from("00000000-0000-4000-8000-000000000001"),
        UnixNanos::from(1_000_000_000),
        None,
        None,
        None,
    ))
}

fn install_external_egress(encoding: SerializationEncoding) {
    let mut message_bus = MessageBus::default();
    message_bus
        .set_external_egress_config(
            Box::new(DiscardingExternalEgress),
            &MessageBusConfig {
                encoding,
                external_streams: Some(vec!["external.test".to_string()]),
                ..Default::default()
            },
        )
        .expect("external message bus config must be valid");

    set_message_bus(Rc::new(RefCell::new(message_bus)));
}

fn reset_message_bus() {
    get_message_bus().borrow_mut().dispose();
    set_message_bus(Rc::new(RefCell::new(MessageBus::default())));
}

struct DiscardingExternalEgress;

impl MessageBusExternalEgress for DiscardingExternalEgress {
    fn is_closed(&self) -> bool {
        false
    }

    fn publish(&self, message: BusMessage) {
        black_box(message);
    }

    fn close(&mut self) {}
}

// --
// Benchmark: Full router publish path (the key comparison)
// --

fn bench_router_publish(c: &mut Criterion) {
    let quote = QuoteTick::default();

    let mut group = c.benchmark_group("Router publish (single topic)");
    group.throughput(Throughput::Elements(1));

    // Any-based router with single exact topic
    group.bench_function("Any-based router", |b| {
        let mut router = AnyTopicRouter::new();

        let handler = shareable_handler(Rc::new(CountingAnyHandler {
            id: Ustr::from("handler"),
        }));

        let pattern: MStr<Pattern> = MStr::from("data.quotes.BINANCE.BTCUSDT");
        router.subscribe(pattern, handler);

        let topic: MStr<Topic> = MStr::from("data.quotes.BINANCE.BTCUSDT");

        // Warm cache
        router.publish(topic, &quote as &dyn Any);

        b.iter(|| {
            router.publish(black_box(topic), black_box(&quote as &dyn Any));
        });
    });

    // Typed router with single exact topic
    group.bench_function("Typed router", |b| {
        let mut router = TopicRouter::<QuoteTick>::new();

        let handler = TypedHandler::new(CountingTypedHandler {
            id: Ustr::from("handler"),
        });

        let pattern: MStr<Pattern> = MStr::from("data.quotes.BINANCE.BTCUSDT");
        router.subscribe(pattern, handler, 0);

        let topic: MStr<Topic> = MStr::from("data.quotes.BINANCE.BTCUSDT");

        // Warm cache
        router.publish(topic, &quote);

        b.iter(|| {
            router.publish(black_box(topic), black_box(&quote));
        });
    });

    group.finish();
}

// --
// Benchmark: Multiple subscribers (realistic pub/sub)
// --

fn bench_router_multiple_subscribers(c: &mut Criterion) {
    let quote = QuoteTick::default();

    let mut group = c.benchmark_group("Router with multiple subscribers");
    for sub_count in [1, 5, 10] {
        group.throughput(Throughput::Elements(sub_count as u64));

        group.bench_with_input(
            BenchmarkId::new("Any-based", sub_count),
            &sub_count,
            |b, &count| {
                let mut router = AnyTopicRouter::new();
                let pattern: MStr<Pattern> = MStr::from("data.quotes.BINANCE.BTCUSDT");

                for i in 0..count {
                    let handler = shareable_handler(Rc::new(CountingAnyHandler {
                        id: Ustr::from(&format!("handler_{i}")),
                    }));

                    router.subscribe(pattern, handler);
                }

                let topic: MStr<Topic> = MStr::from("data.quotes.BINANCE.BTCUSDT");
                router.publish(topic, &quote as &dyn Any); // warm

                b.iter(|| {
                    router.publish(black_box(topic), black_box(&quote as &dyn Any));
                });
            },
        );

        group.bench_with_input(
            BenchmarkId::new("Typed", sub_count),
            &sub_count,
            |b, &count| {
                let mut router = TopicRouter::<QuoteTick>::new();
                let pattern: MStr<Pattern> = MStr::from("data.quotes.BINANCE.BTCUSDT");

                for i in 0..count {
                    let handler = TypedHandler::new(CountingTypedHandler {
                        id: Ustr::from(&format!("handler_{i}")),
                    });

                    router.subscribe(pattern, handler, 0);
                }

                let topic: MStr<Topic> = MStr::from("data.quotes.BINANCE.BTCUSDT");
                router.publish(topic, &quote); // warm

                b.iter(|| {
                    router.publish(black_box(topic), black_box(&quote));
                });
            },
        );
    }

    group.finish();
}

// --
// Benchmark: Wildcard pattern matching
// --

fn bench_router_wildcards(c: &mut Criterion) {
    let quote = QuoteTick::default();

    let mut group = c.benchmark_group("Router with wildcard patterns");
    group.throughput(Throughput::Elements(1));

    // Pattern: data.quotes.*.BTCUSDT (matches any venue)
    group.bench_function("Any-based (wildcard)", |b| {
        let mut router = AnyTopicRouter::new();

        let handler = shareable_handler(Rc::new(CountingAnyHandler {
            id: Ustr::from("handler"),
        }));

        let pattern: MStr<Pattern> = MStr::from("data.quotes.*.BTCUSDT");
        router.subscribe(pattern, handler);

        let topic: MStr<Topic> = MStr::from("data.quotes.BINANCE.BTCUSDT");
        router.publish(topic, &quote as &dyn Any); // warm

        b.iter(|| {
            router.publish(black_box(topic), black_box(&quote as &dyn Any));
        });
    });

    group.bench_function("Typed (wildcard)", |b| {
        let mut router = TopicRouter::<QuoteTick>::new();

        let handler = TypedHandler::new(CountingTypedHandler {
            id: Ustr::from("handler"),
        });

        let pattern: MStr<Pattern> = MStr::from("data.quotes.*.BTCUSDT");
        router.subscribe(pattern, handler, 0);

        let topic: MStr<Topic> = MStr::from("data.quotes.BINANCE.BTCUSDT");
        router.publish(topic, &quote); // warm

        b.iter(|| {
            router.publish(black_box(topic), black_box(&quote));
        });
    });

    group.finish();
}

// --
// Benchmark: Cold-path publish (first time topic seen, cache miss + pattern scan)
// --

fn bench_cold_path_publish(c: &mut Criterion) {
    let quote = QuoteTick::default();

    let mut group = c.benchmark_group("Cold-path publish (cache miss)");
    group.throughput(Throughput::Elements(1));

    // Any-based: first publish to new topic triggers pattern matching
    group.bench_function("Any-based", |b| {
        b.iter_with_setup(
            || {
                let mut router = AnyTopicRouter::new();

                let handler = shareable_handler(Rc::new(CountingAnyHandler {
                    id: Ustr::from("handler"),
                }));

                let pattern: MStr<Pattern> = MStr::from("data.quotes.*.*");
                router.subscribe(pattern, handler);
                router
            },
            |mut router| {
                let topic: MStr<Topic> = MStr::from("data.quotes.BINANCE.BTCUSDT");
                router.publish(black_box(topic), black_box(&quote as &dyn Any));
            },
        );
    });

    // Typed: first publish to new topic triggers pattern matching
    group.bench_function("Typed", |b| {
        b.iter_with_setup(
            || {
                let mut router = TopicRouter::<QuoteTick>::new();

                let handler = TypedHandler::new(CountingTypedHandler {
                    id: Ustr::from("handler"),
                });

                let pattern: MStr<Pattern> = MStr::from("data.quotes.*.*");
                router.subscribe(pattern, handler, 0);
                router
            },
            |mut router| {
                let topic: MStr<Topic> = MStr::from("data.quotes.BINANCE.BTCUSDT");
                router.publish(black_box(topic), black_box(&quote));
            },
        );
    });

    group.finish();
}

// --
// Benchmark: High volume (1M messages)
// --

fn bench_high_volume(c: &mut Criterion) {
    let quote = QuoteTick::default();

    let mut group = c.benchmark_group("High volume throughput");
    group.measurement_time(Duration::from_secs(10));
    for msg_count in [100_000_u64, 1_000_000] {
        group.throughput(Throughput::Elements(msg_count));

        group.bench_with_input(
            BenchmarkId::new("Any-based", msg_count),
            &msg_count,
            |b, &count| {
                let mut router = AnyTopicRouter::new();

                let handler = shareable_handler(Rc::new(CountingAnyHandler {
                    id: Ustr::from("handler"),
                }));

                let pattern: MStr<Pattern> = MStr::from("data.quotes.BINANCE.BTCUSDT");
                router.subscribe(pattern, handler);

                let topic: MStr<Topic> = MStr::from("data.quotes.BINANCE.BTCUSDT");
                router.publish(topic, &quote as &dyn Any); // warm

                b.iter(|| {
                    for _ in 0..count {
                        router.publish(topic, &quote as &dyn Any);
                    }
                });
            },
        );

        group.bench_with_input(
            BenchmarkId::new("Typed", msg_count),
            &msg_count,
            |b, &count| {
                let mut router = TopicRouter::<QuoteTick>::new();

                let handler = TypedHandler::new(CountingTypedHandler {
                    id: Ustr::from("handler"),
                });

                let pattern: MStr<Pattern> = MStr::from("data.quotes.BINANCE.BTCUSDT");
                router.subscribe(pattern, handler, 0);

                let topic: MStr<Topic> = MStr::from("data.quotes.BINANCE.BTCUSDT");
                router.publish(topic, &quote); // warm

                b.iter(|| {
                    for _ in 0..count {
                        router.publish(topic, &quote);
                    }
                });
            },
        );
    }

    group.finish();
}

// --
// Benchmark: Mixed topics (realistic workload)
// --

fn bench_mixed_topics(c: &mut Criterion) {
    let quote = QuoteTick::default();

    let mut group = c.benchmark_group("Mixed topics workload");

    // Setup: Subscribe to multiple instruments with wildcard
    let instruments = ["BTCUSDT", "ETHUSDT", "SOLUSDT", "XRPUSDT"];
    let topics: Vec<MStr<Topic>> = instruments
        .iter()
        .map(|i| MStr::from(&format!("data.quotes.BINANCE.{i}")))
        .collect();

    group.throughput(Throughput::Elements(instruments.len() as u64));

    group.bench_function("Any-based (4 instruments)", |b| {
        let mut router = AnyTopicRouter::new();

        // Wildcard subscription for all BINANCE quotes
        let handler = shareable_handler(Rc::new(CountingAnyHandler {
            id: Ustr::from("handler"),
        }));

        let pattern: MStr<Pattern> = MStr::from("data.quotes.BINANCE.*");
        router.subscribe(pattern, handler);

        // Warm all topics
        for topic in &topics {
            router.publish(*topic, &quote as &dyn Any);
        }

        b.iter(|| {
            for topic in &topics {
                router.publish(black_box(*topic), black_box(&quote as &dyn Any));
            }
        });
    });

    group.bench_function("Typed (4 instruments)", |b| {
        let mut router = TopicRouter::<QuoteTick>::new();

        let handler = TypedHandler::new(CountingTypedHandler {
            id: Ustr::from("handler"),
        });

        let pattern: MStr<Pattern> = MStr::from("data.quotes.BINANCE.*");
        router.subscribe(pattern, handler, 0);

        // Warm all topics
        for topic in &topics {
            router.publish(*topic, &quote);
        }

        b.iter(|| {
            for topic in &topics {
                router.publish(black_box(*topic), black_box(&quote));
            }
        });
    });

    group.finish();
}

// --
// Benchmark: RefCell overhead (applies equally to both paths)
// --

use std::cell::RefCell;

fn bench_refcell_overhead(c: &mut Criterion) {
    let quote = QuoteTick::default();

    let mut group = c.benchmark_group("RefCell overhead");
    group.throughput(Throughput::Elements(1));

    // Direct router access (no RefCell)
    group.bench_function("TopicRouter direct", |b| {
        let mut router = TopicRouter::<QuoteTick>::new();

        let handler = TypedHandler::new(CountingTypedHandler {
            id: Ustr::from("handler"),
        });

        let pattern: MStr<Pattern> = "data.quotes.BINANCE.BTCUSDT".into();
        router.subscribe(pattern, handler, 0);

        let topic: MStr<Topic> = "data.quotes.BINANCE.BTCUSDT".into();
        router.publish(topic, &quote); // warm

        b.iter(|| {
            router.publish(black_box(topic), black_box(&quote));
        });
    });

    // Router wrapped in RefCell (simulates MessageBus access pattern)
    group.bench_function("TopicRouter via RefCell", |b| {
        let router = RefCell::new(TopicRouter::<QuoteTick>::new());

        let handler = TypedHandler::new(CountingTypedHandler {
            id: Ustr::from("handler"),
        });

        let pattern: MStr<Pattern> = "data.quotes.BINANCE.BTCUSDT".into();
        router.borrow_mut().subscribe(pattern, handler, 0);

        let topic: MStr<Topic> = "data.quotes.BINANCE.BTCUSDT".into();
        router.borrow_mut().publish(topic, &quote); // warm

        b.iter(|| {
            router
                .borrow_mut()
                .publish(black_box(topic), black_box(&quote));
        });
    });

    // Router wrapped in RefCell + thread_local (full MessageBus pattern)
    group.bench_function("TopicRouter via thread_local + RefCell", |b| {
        thread_local! {
            static ROUTER: RefCell<TopicRouter<QuoteTick>> = RefCell::new(TopicRouter::new());
        }

        ROUTER.with(|router| {
            let handler = TypedHandler::new(CountingTypedHandler {
                id: Ustr::from("handler"),
            });

            let pattern: MStr<Pattern> = "data.quotes.BINANCE.BTCUSDT".into();
            router.borrow_mut().subscribe(pattern, handler, 0);

            let topic: MStr<Topic> = "data.quotes.BINANCE.BTCUSDT".into();
            router.borrow_mut().publish(topic, &quote); // warm

            b.iter(|| {
                router
                    .borrow_mut()
                    .publish(black_box(topic), black_box(&quote));
            });
        });
    });

    group.finish();
}

// Subscribe-time backfill: cost of adding a wildcard subscription when
// N concrete topics are already cached. Each cached topic requires one
// pattern-vs-wildcard match.
fn bench_subscribe_with_cached_topics(c: &mut Criterion) {
    let mut group = c.benchmark_group("Subscribe with cached topics");
    for cached_count in [0_u64, 16, 64, 256] {
        group.throughput(Throughput::Elements(1));
        group.bench_with_input(
            BenchmarkId::new("Any-based", cached_count),
            &cached_count,
            |b, &count| {
                b.iter_with_setup(
                    || {
                        let mut router = AnyTopicRouter::new();

                        let seed_handler = shareable_handler(Rc::new(CountingAnyHandler {
                            id: Ustr::from("seed"),
                        }));

                        let seed_pattern: MStr<Pattern> = "data.quotes.BINANCE.*".into();
                        router.subscribe(seed_pattern, seed_handler);
                        let quote = QuoteTick::default();

                        for i in 0..count {
                            let topic: MStr<Topic> =
                                MStr::from(&format!("data.quotes.BINANCE.SYM{i:04}"));
                            router.publish(topic, &quote as &dyn Any);
                        }

                        router
                    },
                    |mut router| {
                        let handler = shareable_handler(Rc::new(CountingAnyHandler {
                            id: Ustr::from("late"),
                        }));

                        let pattern: MStr<Pattern> = "data.*.BINANCE.*".into();
                        router.subscribe(black_box(pattern), black_box(handler));
                    },
                );
            },
        );
    }

    group.finish();
}

fn bench_quote_fanout(c: &mut Criterion) {
    let bus = Rc::new(RefCell::new(MessageBus::default()));
    set_message_bus(Rc::clone(&bus));
    let fanout_topic: MStr<Topic> = "data.quotes.SIM.FANOUT".into();
    let outer_topic: MStr<Topic> = "data.quotes.SIM.OUTER".into();
    let subscriber_count = 128;
    for index in 0..subscriber_count {
        subscribe_quotes(
            fanout_topic.into(),
            TypedHandler::new(NoopTypedHandler {
                id: Ustr::from(&format!("fanout-handler-{index}")),
            }),
            None,
        );
    }

    subscribe_quotes(
        outer_topic.into(),
        TypedHandler::from_with_id("fanout-forwarder", move |quote| {
            publish_quote(fanout_topic, quote);
        }),
        None,
    );

    assert_eq!(
        exact_subscriber_count_quotes(fanout_topic),
        subscriber_count
    );
    let quote = QuoteTick::default();
    publish_quote(outer_topic, &quote);
    assert_eq!(bus.borrow().pub_count(), 2);

    let mut group = c.benchmark_group("Message bus quote fanout");

    group.bench_function("reentrant", |b| {
        b.iter(|| publish_quote(black_box(outer_topic), black_box(&quote)));
    });

    group.bench_function("steady", |b| {
        publish_quote(fanout_topic, &quote);
        b.iter(|| publish_quote(black_box(fanout_topic), black_box(&quote)));
    });

    group.finish();
}

criterion_group!(
    benches,
    bench_noop_dispatch,
    bench_message_bus_dispatch,
    bench_external_egress,
    bench_typed_ingress,
    bench_router_publish,
    bench_cold_path_publish,
    bench_router_multiple_subscribers,
    bench_router_wildcards,
    bench_high_volume,
    bench_mixed_topics,
    bench_refcell_overhead,
    bench_subscribe_with_cached_topics,
    // Spill the persistent quote buffer after the other publication benchmarks
    bench_quote_fanout,
);
criterion_main!(benches);
