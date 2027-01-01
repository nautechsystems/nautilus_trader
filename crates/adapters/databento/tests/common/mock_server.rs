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

//! Mock Databento LSG (Live Streaming Gateway) server for integration testing.
//!
//! Modeled after databento's own `MockGateway` + `Fixture` pattern
//! in `databento-0.44.0/src/live/client.rs`.

use std::{fmt::Debug, sync::Arc};

use databento::dbn::{MetadataBuilder, SType, encode::dbn::AsyncMetadataEncoder, record::HasRType};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

pub(crate) enum MockEvent {
    Authenticate,
    AuthenticateReject(String),
    AuthenticateRejectNotify(String, tokio::sync::oneshot::Sender<()>),
    ExpectSubscription,
    ExpectSubscriptionLine(tokio::sync::oneshot::Sender<String>),
    ExpectEof(tokio::sync::oneshot::Sender<std::io::Result<Vec<u8>>>),
    Start,
    StartNotify(tokio::sync::oneshot::Sender<()>),
    SendRecord(Box<dyn AsRef<[u8]> + Send>),
    #[allow(dead_code, reason = "used by the clients benchmark target")]
    SendBytes(Arc<[u8]>),
    Disconnect,
    Exit,
}

impl Debug for MockEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Authenticate => write!(f, "Authenticate"),
            Self::AuthenticateReject(msg) => write!(f, "AuthenticateReject({msg:?})"),
            Self::AuthenticateRejectNotify(msg, _) => {
                write!(f, "AuthenticateRejectNotify({msg:?})")
            }
            Self::ExpectSubscription => write!(f, "ExpectSubscription"),
            Self::ExpectSubscriptionLine(_) => write!(f, "ExpectSubscriptionLine"),
            Self::ExpectEof(_) => write!(f, "ExpectEof"),
            Self::Start => write!(f, "Start"),
            Self::StartNotify(_) => write!(f, "StartNotify"),
            Self::SendRecord(_) => write!(f, "SendRecord"),
            Self::SendBytes(_) => write!(f, "SendBytes"),
            Self::Disconnect => write!(f, "Disconnect"),
            Self::Exit => write!(f, "Exit"),
        }
    }
}

struct MockGateway {
    dataset: String,
    listener: TcpListener,
    stream: Option<BufReader<TcpStream>>,
}

impl MockGateway {
    async fn new(dataset: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        Self {
            dataset,
            listener,
            stream: None,
        }
    }

    fn port(&self) -> u16 {
        self.listener.local_addr().unwrap().port()
    }

    async fn accept(&mut self) {
        let stream = self.listener.accept().await.unwrap().0;
        stream.set_nodelay(true).unwrap();
        self.stream = Some(BufReader::new(stream));
    }

    async fn authenticate(&mut self) {
        self.accept().await;
        self.send_text("lsg-test\n").await;
        self.send_text("cram=test-challenge\n").await;
        let _auth_line = self.read_line().await;
        self.send_text("success=1|session_id=test-session\n").await;
    }

    async fn authenticate_reject(&mut self, error: &str) {
        self.accept().await;
        self.send_text("lsg-test\n").await;
        self.send_text("cram=test-challenge\n").await;
        let _auth_line = self.read_line().await;
        self.send_text(&format!("success=0|error={error}\n")).await;
        self.stream().flush().await.unwrap();
    }

    async fn expect_subscription(&mut self) -> String {
        self.read_line().await
    }

    async fn start(&mut self) {
        let start_line = self.read_line().await;
        assert_eq!(start_line.trim(), "start_session");

        let dataset = self.dataset.clone();
        let stream = self.stream();
        let metadata = MetadataBuilder::new()
            .dataset(dataset)
            .start(1_000_000_000_u64)
            .schema(None)
            .stype_in(None)
            .stype_out(SType::InstrumentId)
            .build();
        let mut encoder = AsyncMetadataEncoder::new(stream);
        encoder.encode(&metadata).await.unwrap();
    }

    async fn send_record(&mut self, record: Box<dyn AsRef<[u8]> + Send>) {
        let bytes = (*record).as_ref();
        let half = bytes.len() / 2;
        self.stream().write_all(&bytes[..half]).await.unwrap();
        self.stream().flush().await.unwrap();
        self.stream().write_all(&bytes[half..]).await.unwrap();
        self.stream().flush().await.unwrap();
    }

    async fn send_bytes(&mut self, bytes: Arc<[u8]>) {
        self.stream().write_all(&bytes).await.unwrap();
        self.stream().flush().await.unwrap();
    }

    async fn disconnect(&mut self) {
        if let Some(stream) = self.stream.as_mut() {
            stream.shutdown().await.unwrap();
        }
        self.stream = None;
    }

    async fn send_text(&mut self, text: &str) {
        self.stream().write_all(text.as_bytes()).await.unwrap();
    }

    async fn read_line(&mut self) -> String {
        let mut line = String::new();
        self.stream().read_line(&mut line).await.unwrap();
        line
    }

    fn stream(&mut self) -> &mut BufReader<TcpStream> {
        self.stream.as_mut().expect("no active connection")
    }
}

pub(crate) struct MockLsgServer {
    tx: tokio::sync::mpsc::UnboundedSender<MockEvent>,
    port: u16,
    task: tokio::task::JoinHandle<()>,
}

impl MockLsgServer {
    pub(crate) async fn new(dataset: &str) -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut gateway = MockGateway::new(dataset.to_string()).await;
        let port = gateway.port();

        let task = tokio::task::spawn(async move {
            loop {
                match rx.recv().await {
                    Some(MockEvent::Authenticate) => gateway.authenticate().await,
                    Some(MockEvent::AuthenticateReject(error)) => {
                        gateway.authenticate_reject(&error).await;
                    }
                    Some(MockEvent::AuthenticateRejectNotify(error, done)) => {
                        gateway.authenticate_reject(&error).await;
                        let _ = done.send(());
                    }
                    Some(MockEvent::ExpectSubscription) => {
                        let _ = gateway.expect_subscription().await;
                    }
                    Some(MockEvent::ExpectSubscriptionLine(reply)) => {
                        let line = gateway.expect_subscription().await;
                        let _ = reply.send(line);
                    }
                    Some(MockEvent::ExpectEof(reply)) => {
                        let mut trailing = Vec::new();
                        let result = gateway
                            .stream()
                            .read_to_end(&mut trailing)
                            .await
                            .map(|_| trailing);
                        let _ = reply.send(result);
                    }
                    Some(MockEvent::Start) => gateway.start().await,
                    Some(MockEvent::StartNotify(done)) => {
                        gateway.start().await;
                        let _ = done.send(());
                    }
                    Some(MockEvent::SendRecord(record)) => gateway.send_record(record).await,
                    Some(MockEvent::SendBytes(bytes)) => gateway.send_bytes(bytes).await,
                    Some(MockEvent::Disconnect) => gateway.disconnect().await,
                    Some(MockEvent::Exit) | None => break,
                }
            }
        });

        Self { tx, port, task }
    }

    pub(crate) fn addr(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    pub(crate) fn authenticate(&self) {
        self.tx.send(MockEvent::Authenticate).unwrap();
    }

    pub(crate) fn authenticate_reject(&self, error: &str) {
        self.tx
            .send(MockEvent::AuthenticateReject(error.to_string()))
            .unwrap();
    }

    pub(crate) fn authenticate_reject_notify(
        &self,
        error: &str,
    ) -> tokio::sync::oneshot::Receiver<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(MockEvent::AuthenticateRejectNotify(error.to_string(), tx))
            .unwrap();
        rx
    }

    pub(crate) fn expect_subscription(&self) {
        self.tx.send(MockEvent::ExpectSubscription).unwrap();
    }

    pub(crate) fn expect_subscription_line(&self) -> tokio::sync::oneshot::Receiver<String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tx.send(MockEvent::ExpectSubscriptionLine(tx)).unwrap();
        rx
    }

    pub(crate) fn expect_eof(&self) -> tokio::sync::oneshot::Receiver<std::io::Result<Vec<u8>>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tx.send(MockEvent::ExpectEof(tx)).unwrap();
        rx
    }

    pub(crate) fn start(&self) {
        self.tx.send(MockEvent::Start).unwrap();
    }

    pub(crate) fn start_notify(&self) -> tokio::sync::oneshot::Receiver<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tx.send(MockEvent::StartNotify(tx)).unwrap();
        rx
    }

    pub(crate) fn send_record<R>(&self, record: R)
    where
        R: HasRType + AsRef<[u8]> + Clone + Send + 'static,
    {
        self.tx
            .send(MockEvent::SendRecord(Box::new(record)))
            .unwrap();
    }

    #[allow(dead_code, reason = "used by the clients benchmark target")]
    pub(crate) fn send_bytes(&self, bytes: Arc<[u8]>) {
        self.tx.send(MockEvent::SendBytes(bytes)).unwrap();
    }

    pub(crate) fn disconnect(&self) {
        self.tx.send(MockEvent::Disconnect).unwrap();
    }

    pub(crate) async fn stop(self) {
        self.tx.send(MockEvent::Exit).unwrap();
        self.task.await.unwrap();
    }
}
