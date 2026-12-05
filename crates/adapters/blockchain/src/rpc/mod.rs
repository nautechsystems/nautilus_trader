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

//! RPC client implementations for blockchain network communication.
//!
//! This module provides JSON-RPC client implementations for communicating with various
//! blockchain networks via HTTP and WebSocket connections. It includes specialized
//! clients for different networks (Ethereum, Polygon, Arbitrum, Base, BSC) and common
//! utilities for handling RPC requests and responses.

use alloy::primitives::Address;
use enum_dispatch::enum_dispatch;
use nautilus_live::SocketControl;
use nautilus_network::websocket::TransportBackend;

use crate::rpc::{
    chains::{
        arbitrum::ArbitrumRpcClient, base::BaseRpcClient, bsc::BscRpcClient,
        ethereum::EthereumRpcClient, polygon::PolygonRpcClient,
    },
    error::BlockchainRpcClientError,
    types::{BlockchainMessage, RpcEventType},
};

pub mod chains;
pub mod core;
pub mod error;
pub mod http;
pub mod log;
pub mod providers;
pub mod types;
pub mod utils;

#[cfg(feature = "hypersync")]
pub(crate) mod verification;

#[enum_dispatch(BlockchainRpcClient)]
#[derive(Debug)]
pub enum BlockchainRpcClientAny {
    Arbitrum(ArbitrumRpcClient),
    Base(BaseRpcClient),
    Bsc(BscRpcClient),
    Ethereum(EthereumRpcClient),
    Polygon(PolygonRpcClient),
}

#[cfg(feature = "hypersync")]
impl BlockchainRpcClientAny {
    pub(crate) async fn next_rpc_update(
        &mut self,
    ) -> Result<core::RpcStreamUpdate, BlockchainRpcClientError> {
        let client = match self {
            Self::Arbitrum(client) => &mut client.base_client,
            Self::Base(client) => &mut client.base_client,
            Self::Bsc(client) => &mut client.base_client,
            Self::Ethereum(client) => &mut client.base_client,
            Self::Polygon(client) => &mut client.base_client,
        };

        client.next_rpc_update().await
    }
}

#[async_trait::async_trait]
#[enum_dispatch]
pub trait BlockchainRpcClient {
    async fn connect(&mut self) -> anyhow::Result<()>;
    async fn subscribe_blocks(&mut self) -> Result<(), BlockchainRpcClientError>;
    async fn subscribe_pool_events(
        &mut self,
        event_type: RpcEventType,
        addresses: &[Address],
        event_signature: String,
    ) -> Result<(), BlockchainRpcClientError>;
    async fn unsubscribe_blocks(&mut self) -> Result<(), BlockchainRpcClientError>;
    async fn next_rpc_message(&mut self) -> Result<BlockchainMessage, BlockchainRpcClientError>;
    fn set_transport_backend(&mut self, backend: TransportBackend);
    fn set_socket_control(&mut self, control: SocketControl);
}
