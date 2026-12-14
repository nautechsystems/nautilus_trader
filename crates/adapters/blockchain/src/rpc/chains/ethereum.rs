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

use alloy::primitives::Address;
use nautilus_live::SocketControl;
use nautilus_model::defi::chain::chains;
use nautilus_network::websocket::TransportBackend;

use crate::rpc::{
    BlockchainRpcClient,
    core::CoreBlockchainRpcClient,
    error::BlockchainRpcClientError,
    types::{BlockchainMessage, RpcEventType},
};

#[derive(Debug)]
pub struct EthereumRpcClient {
    pub(in crate::rpc) base_client: CoreBlockchainRpcClient,
}

impl EthereumRpcClient {
    pub fn new(wss_rpc_url: String, proxy_url: Option<String>) -> Self {
        let base_client =
            CoreBlockchainRpcClient::new(chains::ETHEREUM.clone(), wss_rpc_url, proxy_url);

        Self { base_client }
    }
}

#[async_trait::async_trait]
impl BlockchainRpcClient for EthereumRpcClient {
    async fn connect(&mut self) -> anyhow::Result<()> {
        self.base_client.connect().await
    }

    async fn subscribe_blocks(&mut self) -> Result<(), BlockchainRpcClientError> {
        self.base_client.subscribe_blocks().await
    }

    async fn subscribe_pool_events(
        &mut self,
        event_type: RpcEventType,
        addresses: &[Address],
        event_signature: String,
    ) -> Result<(), BlockchainRpcClientError> {
        self.base_client
            .subscribe_pool_events(event_type, addresses, event_signature)
            .await
    }

    async fn unsubscribe_blocks(&mut self) -> Result<(), BlockchainRpcClientError> {
        self.base_client.unsubscribe_blocks().await
    }

    async fn next_rpc_message(&mut self) -> Result<BlockchainMessage, BlockchainRpcClientError> {
        self.base_client.next_rpc_message().await
    }

    fn set_transport_backend(&mut self, backend: TransportBackend) {
        self.base_client.set_transport_backend(backend);
    }

    fn set_socket_control(&mut self, control: SocketControl) {
        self.base_client.set_socket_control(control);
    }
}
