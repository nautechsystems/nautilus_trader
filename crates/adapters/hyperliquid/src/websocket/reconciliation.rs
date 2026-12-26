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

use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use anyhow::Context;
use nautilus_network::websocket::{SubscriptionState, WebSocketClient};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_tungstenite::tungstenite::Message;
use ustr::Ustr;

use crate::common::consts::HYPERLIQUID_WS_MESSAGES_PER_MINUTE;

pub(super) const RECONCILIATION_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug)]
pub(crate) struct ReconciliationSnapshot {
    pub(crate) orders: Vec<Value>,
    pub(crate) positions: Vec<Value>,
}

pub(super) struct ReconciliationSubscriptions {
    user: String,
    dexes: Vec<Option<Ustr>>,
}

impl ReconciliationSubscriptions {
    pub(super) fn new(user: &str, dexes: &[Option<Ustr>]) -> Self {
        Self {
            user: user.to_string(),
            dexes: dexes.to_vec(),
        }
    }

    pub(super) fn user(&self) -> &str {
        &self.user
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = String> {
        self.requests().map(|request| request.key(&self.user))
    }

    pub(super) async fn collect(
        &self,
        socket: &WebSocketClient,
        receiver: tokio::sync::mpsc::UnboundedReceiver<(u64, Message)>,
        message_key: Ustr,
    ) -> anyhow::Result<ReconciliationSnapshot> {
        let subscriptions = SubscriptionState::new(':');
        let epoch = socket.connection_epoch();
        let ((), snapshot) = tokio::try_join!(
            self.subscribe(socket, &subscriptions, message_key, epoch),
            self.receive(receiver, &subscriptions, epoch),
        )?;
        anyhow::ensure!(
            socket.is_active() && socket.connection_epoch() == epoch,
            "Hyperliquid reconciliation WebSocket connection changed"
        );
        Ok(snapshot)
    }

    fn requests(&self) -> impl Iterator<Item = SnapshotSubscription<'_>> {
        self.dexes
            .iter()
            .filter_map(Option::as_deref)
            .map(|dex| SnapshotSubscription::OpenOrders {
                user: &self.user,
                dex,
            })
            .chain(std::iter::once(
                SnapshotSubscription::AllDexsClearinghouseState { user: &self.user },
            ))
    }

    async fn subscribe(
        &self,
        socket: &WebSocketClient,
        subscriptions: &SubscriptionState,
        message_key: Ustr,
        epoch: u64,
    ) -> anyhow::Result<()> {
        let pace = Duration::from_secs(60) / HYPERLIQUID_WS_MESSAGES_PER_MINUTE;
        let mut sends = tokio::time::interval(pace);
        sends.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        for request in self.requests() {
            sends.tick().await;
            subscriptions.mark_subscribe(&request.key(&self.user));
            let payload = serde_json::json!({"method": "subscribe", "subscription": request});
            socket
                .send_text_on_connection(payload.to_string(), Some(&[message_key]), epoch)
                .await
                .context("failed to send Hyperliquid reconciliation subscription")?;
        }

        Ok(())
    }

    async fn receive(
        &self,
        mut receiver: tokio::sync::mpsc::UnboundedReceiver<(u64, Message)>,
        subscriptions: &SubscriptionState,
        epoch: u64,
    ) -> anyhow::Result<ReconciliationSnapshot> {
        let expected: HashSet<_> = self
            .dexes
            .iter()
            .map(|dex| dex.as_deref().unwrap_or_default())
            .collect();
        let mut orders = HashMap::new();
        let mut position_rows = None;

        let positions = loop {
            let (frame_epoch, message) = receiver
                .recv()
                .await
                .context("Hyperliquid reconciliation WebSocket closed before complete coverage")?;
            anyhow::ensure!(
                frame_epoch == epoch,
                "Hyperliquid reconciliation snapshot belongs to a different connection"
            );

            let Message::Text(text) = message else {
                continue;
            };

            let message = serde_json::from_str(&text)
                .context("invalid Hyperliquid reconciliation WebSocket frame")?;

            match message {
                SnapshotMessage::SubscriptionResponse { subscription } => {
                    self.check_user(subscription.user())?;
                    subscriptions.confirm_subscribe(&subscription.key(&self.user));
                }
                SnapshotMessage::OpenOrders {
                    user,
                    dex,
                    orders: rows,
                } => {
                    self.check_user(user)?;
                    let dex = expected
                        .get(dex)
                        .copied()
                        .filter(|dex| !dex.is_empty())
                        .context("Hyperliquid open-order snapshot names an unexpected DEX")?;
                    validate_row_dex(
                        dex,
                        rows.iter()
                            .map(|row| row.get("coin").and_then(Value::as_str)),
                    )?;
                    let subscription = SnapshotSubscription::OpenOrders { user, dex };
                    subscriptions.confirm_subscribe(&subscription.key(&self.user));
                    orders.insert(dex, rows);
                }
                SnapshotMessage::AllDexsClearinghouseState {
                    user,
                    clearinghouse_states,
                } => {
                    self.check_user(user)?;
                    position_rows = Some(covered_positions(clearinghouse_states, &expected)?);
                    let subscription = SnapshotSubscription::AllDexsClearinghouseState { user };
                    subscriptions.confirm_subscribe(&subscription.key(&self.user));
                }
                SnapshotMessage::Error(_) => {
                    anyhow::bail!("Hyperliquid rejected a reconciliation subscription");
                }
                SnapshotMessage::Other => {}
            }

            let Some(positions) = position_rows.take_if(|_| orders.len() + 1 == expected.len())
            else {
                continue;
            };

            break positions;
        };

        Ok(ReconciliationSnapshot {
            orders: self
                .dexes
                .iter()
                .filter_map(Option::as_deref)
                .filter_map(|dex| orders.remove(dex))
                .flatten()
                .collect(),
            positions,
        })
    }

    fn check_user(&self, user: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            user.eq_ignore_ascii_case(&self.user),
            "Hyperliquid reconciliation frame belongs to a different account"
        );
        Ok(())
    }
}

fn covered_positions(
    states: Vec<(&str, PositionRows)>,
    expected: &HashSet<&str>,
) -> anyhow::Result<Vec<Value>> {
    anyhow::ensure!(
        states.len() == expected.len(),
        "Hyperliquid perpetual position snapshot does not cover every DEX"
    );
    let mut covered = HashSet::with_capacity(states.len());
    let mut positions = Vec::new();

    for (dex, state) in states {
        anyhow::ensure!(
            expected.contains(dex) && covered.insert(dex),
            "Hyperliquid perpetual position snapshot names an unexpected or duplicate DEX"
        );
        validate_row_dex(
            dex,
            state.asset_positions.iter().map(|row| {
                row.get("position")
                    .and_then(|position| position.get("coin"))
                    .and_then(Value::as_str)
            }),
        )?;

        positions.extend(state.asset_positions);
    }

    Ok(positions)
}

fn validate_row_dex<'a>(
    dex: &str,
    mut coins: impl Iterator<Item = Option<&'a str>>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        coins.all(|coin| coin
            .is_some_and(|coin| { coin.split_once(':').map_or("", |(prefix, _)| prefix) == dex })),
        "Hyperliquid reconciliation row is missing its coin or belongs to a different DEX"
    );
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum SnapshotSubscription<'a> {
    OpenOrders { user: &'a str, dex: &'a str },
    AllDexsClearinghouseState { user: &'a str },
}

impl<'a> SnapshotSubscription<'a> {
    const fn user(&self) -> &'a str {
        match *self {
            Self::OpenOrders { user, .. } | Self::AllDexsClearinghouseState { user } => user,
        }
    }

    fn key(&self, user: &str) -> String {
        match self {
            Self::OpenOrders { dex, .. } => format!("openOrders:{user}:{dex}"),
            Self::AllDexsClearinghouseState { .. } => format!("allDexsClearinghouseState:{user}"),
        }
    }
}

#[derive(Deserialize)]
#[serde(
    tag = "channel",
    content = "data",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum SnapshotMessage<'a> {
    SubscriptionResponse {
        #[serde(borrow)]
        subscription: SnapshotSubscription<'a>,
    },
    OpenOrders {
        user: &'a str,
        dex: &'a str,
        orders: Vec<Value>,
    },
    AllDexsClearinghouseState {
        user: &'a str,
        clearinghouse_states: Vec<(&'a str, PositionRows)>,
    },
    Error(serde::de::IgnoredAny),
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PositionRows {
    asset_positions: Vec<Value>,
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::json;

    use super::*;

    const USER: &str = "0x000000000000000000000000000000000000000a";

    #[tokio::test]
    async fn accepts_captured_active_and_empty_dex_snapshots() {
        let frames: Vec<Value> = serde_json::from_str(include_str!(
            "../../test_data/ws_reconciliation_snapshots.json"
        ))
        .unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let dexes = [None, Some(Ustr::from("xyz")), Some(Ustr::from("KNETIQ"))];
        let requests = ReconciliationSubscriptions::new(USER, &dexes);
        let subscriptions = SubscriptionState::new(':');

        for frame in frames {
            tx.send((7, Message::Text(frame.to_string().into())))
                .unwrap();
        }

        drop(tx);

        let snapshot = requests.receive(rx, &subscriptions, 7).await.unwrap();

        let [order] = snapshot.orders.as_slice() else {
            panic!("expected one open order: {:?}", snapshot.orders);
        };

        assert_eq!(order["oid"], 1234);
        assert_eq!(order["coin"], "xyz:NVDA");
        assert_eq!(order["limitPx"], "222.31");
        assert_eq!(order["sz"], "0.078");

        let [primary, builder] = snapshot.positions.as_slice() else {
            panic!("expected two positions: {:?}", snapshot.positions);
        };

        assert_eq!(primary["position"]["coin"], "BTC");
        assert_eq!(primary["position"]["szi"], "-0.00054");
        assert_eq!(builder["position"]["coin"], "xyz:NVDA");
        assert_eq!(builder["position"]["szi"], "1.655");
        assert_eq!(builder["position"]["entryPx"], "213.089");
    }

    fn position_snapshot(dexes: &[&str]) -> Value {
        let states: Vec<_> = dexes
            .iter()
            .map(|dex| json!([dex, {"assetPositions": []}]))
            .collect();
        json!({
            "channel": "allDexsClearinghouseState",
            "data": {"user": USER, "clearinghouseStates": states},
        })
    }

    fn order_snapshot(user: &str, dex: &str, orders: &Value) -> Value {
        json!({
            "channel": "openOrders",
            "data": {"user": user, "dex": dex, "orders": orders},
        })
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn acknowledgements_and_repeated_dex_snapshots_leave_missing_scope_uncovered() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let dexes = [None, Some(Ustr::from("first")), Some(Ustr::from("second"))];
        let requests = ReconciliationSubscriptions::new(USER, &dexes);
        let subscriptions = SubscriptionState::new(':');
        let ack = json!({
            "channel": "subscriptionResponse",
            "data": {"subscription": {"type": "openOrders", "user": USER, "dex": "second"}},
        });
        subscriptions.mark_subscribe(&format!("openOrders:{USER}:second"));

        for frame in [
            ack,
            position_snapshot(&["", "first", "second"]),
            order_snapshot(USER, "first", &json!([])),
            order_snapshot(USER, "first", &json!([])),
        ] {
            tx.send((0, Message::Text(frame.to_string().into())))
                .unwrap();
        }

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            requests.receive(rx, &subscriptions, 0),
        )
        .await;
        let late = order_snapshot(USER, "second", &json!([]));

        assert!(result.is_err());
        assert_eq!(subscriptions.len(), 1);
        assert!(
            tx.send((0, Message::Text(late.to_string().into())))
                .is_err()
        );
    }

    #[rstest]
    #[case::missing(&["", "other"], "Hyperliquid perpetual position snapshot does not cover every DEX")]
    #[case::duplicate(&["", "other", "other"], "Hyperliquid perpetual position snapshot names an unexpected or duplicate DEX")]
    #[case::unknown(&["", "other", "new"], "Hyperliquid perpetual position snapshot names an unexpected or duplicate DEX")]
    #[tokio::test]
    async fn rejects_incomplete_position_scopes(
        #[case] dex_names: &[&str],
        #[case] expected_error: &str,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let dexes = [None, Some(Ustr::from("first")), Some(Ustr::from("other"))];
        let requests = ReconciliationSubscriptions::new(USER, &dexes);
        let subscriptions = SubscriptionState::new(':');

        for frame in [
            order_snapshot(USER, "first", &json!([])),
            order_snapshot(USER, "other", &json!([])),
            position_snapshot(dex_names),
        ] {
            tx.send((0, Message::Text(frame.to_string().into())))
                .unwrap();
        }

        let error = requests.receive(rx, &subscriptions, 0).await.unwrap_err();
        assert_eq!(error.to_string(), expected_error);
    }

    #[rstest]
    #[case::another_account(order_snapshot("0x000000000000000000000000000000000000000b", "dex", &json!([])), 0, "Hyperliquid reconciliation frame belongs to a different account")]
    #[case::bad_orders(
        order_snapshot(USER, "dex", &Value::Null),
        0,
        "invalid Hyperliquid reconciliation WebSocket frame"
    )]
    #[case::wrong_dex(order_snapshot(USER, "dex", &json!([{"coin": "wrong:OTHER"}])), 0, "Hyperliquid reconciliation row is missing its coin or belongs to a different DEX")]
    #[case::connection_changed(order_snapshot(USER, "dex", &json!([])), 1, "Hyperliquid reconciliation snapshot belongs to a different connection")]
    #[case::rejected(json!({"channel": "error", "data": "rejected"}), 0, "Hyperliquid rejected a reconciliation subscription")]
    #[tokio::test]
    async fn rejects_invalid_order_snapshots(
        #[case] frame: Value,
        #[case] frame_epoch: u64,
        #[case] expected_error: &str,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let dexes = [None, Some(Ustr::from("dex"))];
        let requests = ReconciliationSubscriptions::new(USER, &dexes);
        let subscriptions = SubscriptionState::new(':');
        let positions = position_snapshot(&["", "dex"]);
        tx.send((0, Message::Text(positions.to_string().into())))
            .unwrap();
        tx.send((frame_epoch, Message::Text(frame.to_string().into())))
            .unwrap();

        let error = requests.receive(rx, &subscriptions, 0).await.unwrap_err();
        assert_eq!(error.to_string(), expected_error);
    }
}
