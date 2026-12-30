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
    cell::{Cell, RefCell},
    rc::Rc,
    str::FromStr,
    sync::Arc,
};

use alloy_primitives::{Address, I256, U160, U256};
use nautilus_common::{
    clients::DataClient,
    messages::{
        data::DataCommand,
        defi::{
            DefiRequestCommand, DefiSubscribeCommand, DefiUnsubscribeCommand, RequestPoolSnapshot,
            SubscribeBlocks, SubscribePool, SubscribePoolFeeCollects, SubscribePoolFlashEvents,
            SubscribePoolLiquidityUpdates, SubscribePoolSwaps, UnsubscribeBlocks, UnsubscribePool,
            UnsubscribePoolFeeCollects, UnsubscribePoolFlashEvents,
            UnsubscribePoolLiquidityUpdates, UnsubscribePoolSwaps,
        },
    },
};
use nautilus_core::{Params, UUID4, UnixNanos};
use nautilus_model::{
    defi::{
        AmmType, Block, Blockchain, Chain, Dex, DexType, Pool, PoolFeeCollect,
        PoolFeeProtocolCollect, PoolFeeProtocolUpdate, PoolFlash, PoolIdentifier,
        PoolLiquidityUpdate, PoolLiquidityUpdateType, PoolSwap, Token, chain::chains,
        tick_map::tick_math::get_tick_at_sqrt_ratio,
    },
    identifiers::{ClientId, InstrumentId, Symbol, Venue},
};
use ustr::Ustr;

#[derive(Clone, Copy, Debug)]
pub(crate) enum DefiShape {
    Blocks,
    Pool,
    PoolSwaps,
    PoolLiquidityUpdates,
    PoolFeeCollects,
    PoolFlashEvents,
}

impl DefiShape {
    pub(crate) fn subscribe(
        self,
        chain: Blockchain,
        instrument_id: InstrumentId,
        client_id: ClientId,
        params: Option<Params>,
    ) -> DefiSubscribeCommand {
        let command_id = UUID4::new();
        let ts_init = UnixNanos::from(1);

        match self {
            Self::Blocks => DefiSubscribeCommand::Blocks(SubscribeBlocks {
                chain,
                client_id: Some(client_id),
                command_id,
                ts_init,
                params,
            }),
            Self::Pool => DefiSubscribeCommand::Pool(SubscribePool {
                instrument_id,
                client_id: Some(client_id),
                command_id,
                ts_init,
                params,
            }),
            Self::PoolSwaps => DefiSubscribeCommand::PoolSwaps(SubscribePoolSwaps {
                instrument_id,
                client_id: Some(client_id),
                command_id,
                ts_init,
                params,
            }),
            Self::PoolLiquidityUpdates => {
                DefiSubscribeCommand::PoolLiquidityUpdates(SubscribePoolLiquidityUpdates {
                    instrument_id,
                    client_id: Some(client_id),
                    command_id,
                    ts_init,
                    params,
                })
            }
            Self::PoolFeeCollects => {
                DefiSubscribeCommand::PoolFeeCollects(SubscribePoolFeeCollects {
                    instrument_id,
                    client_id: Some(client_id),
                    command_id,
                    ts_init,
                    params,
                })
            }
            Self::PoolFlashEvents => {
                DefiSubscribeCommand::PoolFlashEvents(SubscribePoolFlashEvents {
                    instrument_id,
                    client_id: Some(client_id),
                    command_id,
                    ts_init,
                    params,
                })
            }
        }
    }

    pub(crate) fn unsubscribe(
        self,
        chain: Blockchain,
        instrument_id: InstrumentId,
        client_id: ClientId,
        ts_init: UnixNanos,
    ) -> DefiUnsubscribeCommand {
        let command_id = UUID4::new();

        match self {
            Self::Blocks => DefiUnsubscribeCommand::Blocks(UnsubscribeBlocks {
                chain,
                client_id: Some(client_id),
                command_id,
                ts_init,
                params: None,
            }),
            Self::Pool => DefiUnsubscribeCommand::Pool(UnsubscribePool {
                instrument_id,
                client_id: Some(client_id),
                command_id,
                ts_init,
                params: None,
            }),
            Self::PoolSwaps => DefiUnsubscribeCommand::PoolSwaps(UnsubscribePoolSwaps {
                instrument_id,
                client_id: Some(client_id),
                command_id,
                ts_init,
                params: None,
            }),
            Self::PoolLiquidityUpdates => {
                DefiUnsubscribeCommand::PoolLiquidityUpdates(UnsubscribePoolLiquidityUpdates {
                    instrument_id,
                    client_id: Some(client_id),
                    command_id,
                    ts_init,
                    params: None,
                })
            }
            Self::PoolFeeCollects => {
                DefiUnsubscribeCommand::PoolFeeCollects(UnsubscribePoolFeeCollects {
                    instrument_id,
                    client_id: Some(client_id),
                    command_id,
                    ts_init,
                    params: None,
                })
            }
            Self::PoolFlashEvents => {
                DefiUnsubscribeCommand::PoolFlashEvents(UnsubscribePoolFlashEvents {
                    instrument_id,
                    client_id: Some(client_id),
                    command_id,
                    ts_init,
                    params: None,
                })
            }
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct DefiClientControls {
    pub(crate) commands: Rc<RefCell<Vec<DataCommand>>>,
    pub(crate) fail_subscribe: Rc<Cell<bool>>,
    pub(crate) fail_unsubscribe: Rc<Cell<bool>>,
    pub(crate) fail_request: Rc<Cell<bool>>,
    pub(crate) fail_disconnect: Rc<Cell<bool>>,
    pub(crate) request_attempts: Rc<Cell<usize>>,
}

pub(crate) struct RecordingDefiClient {
    client_id: ClientId,
    controls: DefiClientControls,
}

impl RecordingDefiClient {
    pub(crate) fn new(client_id: ClientId) -> (Self, DefiClientControls) {
        let controls = DefiClientControls::default();

        let client = Self {
            client_id,
            controls: controls.clone(),
        };

        (client, controls)
    }

    fn record_subscribe(&self, cmd: DefiSubscribeCommand) -> anyhow::Result<()> {
        if self.controls.fail_subscribe.get() {
            anyhow::bail!("injected defi subscribe failure");
        }

        self.controls
            .commands
            .borrow_mut()
            .push(DataCommand::DefiSubscribe(cmd));
        Ok(())
    }

    fn record_unsubscribe(&self, cmd: DefiUnsubscribeCommand) -> anyhow::Result<()> {
        if self.controls.fail_unsubscribe.get() {
            anyhow::bail!("injected defi unsubscribe failure");
        }

        self.controls
            .commands
            .borrow_mut()
            .push(DataCommand::DefiUnsubscribe(cmd));
        Ok(())
    }
}

#[async_trait::async_trait(?Send)]
impl DataClient for RecordingDefiClient {
    fn client_id(&self) -> ClientId {
        self.client_id
    }

    fn venue(&self) -> Option<Venue> {
        None
    }

    fn start(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn is_connected(&self) -> bool {
        true
    }

    fn is_disconnected(&self) -> bool {
        false
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        if self.controls.fail_disconnect.get() {
            anyhow::bail!("injected disconnect failure");
        }

        Ok(())
    }

    fn subscribe_blocks(&mut self, cmd: SubscribeBlocks) -> anyhow::Result<()> {
        self.record_subscribe(DefiSubscribeCommand::Blocks(cmd))
    }

    fn subscribe_pool(&mut self, cmd: SubscribePool) -> anyhow::Result<()> {
        self.record_subscribe(DefiSubscribeCommand::Pool(cmd))
    }

    fn subscribe_pool_swaps(&mut self, cmd: SubscribePoolSwaps) -> anyhow::Result<()> {
        self.record_subscribe(DefiSubscribeCommand::PoolSwaps(cmd))
    }

    fn subscribe_pool_liquidity_updates(
        &mut self,
        cmd: SubscribePoolLiquidityUpdates,
    ) -> anyhow::Result<()> {
        self.record_subscribe(DefiSubscribeCommand::PoolLiquidityUpdates(cmd))
    }

    fn subscribe_pool_fee_collects(&mut self, cmd: SubscribePoolFeeCollects) -> anyhow::Result<()> {
        self.record_subscribe(DefiSubscribeCommand::PoolFeeCollects(cmd))
    }

    fn subscribe_pool_flash_events(&mut self, cmd: SubscribePoolFlashEvents) -> anyhow::Result<()> {
        self.record_subscribe(DefiSubscribeCommand::PoolFlashEvents(cmd))
    }

    fn unsubscribe_blocks(&mut self, cmd: &UnsubscribeBlocks) -> anyhow::Result<()> {
        self.record_unsubscribe(DefiUnsubscribeCommand::Blocks(cmd.clone()))
    }

    fn unsubscribe_pool(&mut self, cmd: &UnsubscribePool) -> anyhow::Result<()> {
        self.record_unsubscribe(DefiUnsubscribeCommand::Pool(cmd.clone()))
    }

    fn unsubscribe_pool_swaps(&mut self, cmd: &UnsubscribePoolSwaps) -> anyhow::Result<()> {
        self.record_unsubscribe(DefiUnsubscribeCommand::PoolSwaps(cmd.clone()))
    }

    fn unsubscribe_pool_liquidity_updates(
        &mut self,
        cmd: &UnsubscribePoolLiquidityUpdates,
    ) -> anyhow::Result<()> {
        self.record_unsubscribe(DefiUnsubscribeCommand::PoolLiquidityUpdates(cmd.clone()))
    }

    fn unsubscribe_pool_fee_collects(
        &mut self,
        cmd: &UnsubscribePoolFeeCollects,
    ) -> anyhow::Result<()> {
        self.record_unsubscribe(DefiUnsubscribeCommand::PoolFeeCollects(cmd.clone()))
    }

    fn unsubscribe_pool_flash_events(
        &mut self,
        cmd: &UnsubscribePoolFlashEvents,
    ) -> anyhow::Result<()> {
        self.record_unsubscribe(DefiUnsubscribeCommand::PoolFlashEvents(cmd.clone()))
    }

    fn request_pool_snapshot(&self, req: RequestPoolSnapshot) -> anyhow::Result<()> {
        self.controls
            .request_attempts
            .set(self.controls.request_attempts.get() + 1);

        if self.controls.fail_request.get() {
            anyhow::bail!("injected pool snapshot request failure");
        }

        self.controls
            .commands
            .borrow_mut()
            .push(DataCommand::DefiRequest(DefiRequestCommand::PoolSnapshot(
                req,
            )));
        Ok(())
    }
}

pub(crate) fn test_instrument_id() -> InstrumentId {
    InstrumentId::new(Symbol::from("ETH/USDC"), Venue::from("UNISWAPV3"))
}

pub(crate) fn test_chain() -> Arc<Chain> {
    Arc::new(chains::ETHEREUM.clone())
}

pub(crate) fn test_dex(chain: &Chain) -> Arc<Dex> {
    Arc::new(Dex::new(
        chain.clone(),
        DexType::UniswapV3,
        "0x1F98431c8aD98523631AE4a59f267346ea31F984",
        12_369_621,
        AmmType::CLAMM,
        "PoolCreated(address,address,uint24,int24,address)",
        "Swap(address,address,int256,int256,uint160,uint128,int24)",
        "Mint(address,address,int24,int24,uint128,uint256,uint256)",
        "Burn(address,int24,int24,uint128,uint256,uint256)",
        "Collect(address,address,int24,int24,uint128,uint128)",
    ))
}

pub(crate) fn make_initialized_pool_and_swap() -> (Pool, PoolSwap) {
    let chain = Arc::new(chains::ETHEREUM.clone());

    let dex = Arc::new(Dex::new(
        chains::ETHEREUM.clone(),
        DexType::UniswapV3,
        "0x1F98431c8aD98523631AE4a59f267346ea31F984",
        0,
        AmmType::CLAMM,
        "PoolCreated",
        "Swap",
        "Mint",
        "Burn",
        "Collect",
    ));

    let token0 = Token::new(
        Arc::clone(&chain),
        Address::from([0x11; 20]),
        "WETH".to_string(),
        "WETH".to_string(),
        18,
    );

    let token1 = Token::new(
        Arc::clone(&chain),
        Address::from([0x22; 20]),
        "USDC".to_string(),
        "USDC".to_string(),
        6,
    );

    let mut pool = Pool::new(
        Arc::clone(&chain),
        Arc::clone(&dex),
        Address::from([0x12; 20]),
        PoolIdentifier::new("0x1234567890123456789012345678901234567890"),
        0_u64,
        token0,
        token1,
        Some(500_u32),
        Some(10_u32),
        UnixNanos::from(1),
    );

    let initial_price = U160::from(79_228_162_514_264_337_593_543_950_336_u128); // sqrt(1) * 2^96
    pool.initialize(initial_price, get_tick_at_sqrt_ratio(initial_price));

    let swap = PoolSwap::new(
        chain,
        dex,
        pool.instrument_id,
        pool.pool_identifier,
        1000_u64,
        "0x123".to_string(),
        0,
        0,
        UnixNanos::default(),
        UnixNanos::default(),
        Address::from([0x12; 20]),
        Address::from([0x12; 20]),
        I256::from_str("1000000000000000000").unwrap(),
        I256::from_str("400000000000000").unwrap(),
        U160::from(59_000_000_000_000_u128),
        1_000_000,
        100,
    );

    (pool, swap)
}

pub(crate) fn create_test_block(chain: Blockchain, number: u64) -> Block {
    Block::new(
        format!("0x{number:064x}"),
        format!("0x{:064x}", number.saturating_sub(1)),
        number,
        Ustr::from("0x0000000000000000000000000000000000000000"),
        30_000_000,
        15_000_000,
        UnixNanos::from(number * 1_000_000_000),
        Some(chain),
    )
}

pub(crate) fn create_test_swap(
    instrument_id: InstrumentId,
    chain: Arc<Chain>,
    dex: Arc<Dex>,
    block: u64,
    tx_index: u32,
    log_index: u32,
) -> PoolSwap {
    PoolSwap::new(
        chain,
        dex,
        instrument_id,
        PoolIdentifier::from_address(Address::ZERO),
        block,
        format!("0x{block:064x}"),
        tx_index,
        log_index,
        UnixNanos::default(),
        UnixNanos::default(),
        Address::ZERO,
        Address::ZERO,
        I256::ZERO,
        I256::ZERO,
        U160::ZERO,
        0,
        0,
    )
}

pub(crate) fn create_test_liquidity_update(
    instrument_id: InstrumentId,
    chain: Arc<Chain>,
    dex: Arc<Dex>,
    block: u64,
    tx_index: u32,
    log_index: u32,
) -> PoolLiquidityUpdate {
    PoolLiquidityUpdate::new(
        chain,
        dex,
        instrument_id,
        PoolIdentifier::from_address(Address::ZERO),
        PoolLiquidityUpdateType::Mint,
        block,
        format!("0x{block:064x}"),
        tx_index,
        log_index,
        None,
        Address::ZERO,
        0,
        U256::ZERO,
        U256::ZERO,
        0,
        0,
        UnixNanos::default(),
        UnixNanos::default(),
    )
}

pub(crate) fn create_test_fee_collect(
    instrument_id: InstrumentId,
    chain: Arc<Chain>,
    dex: Arc<Dex>,
    block: u64,
    tx_index: u32,
    log_index: u32,
) -> PoolFeeCollect {
    PoolFeeCollect::new(
        chain,
        dex,
        instrument_id,
        PoolIdentifier::from_address(Address::ZERO),
        block,
        format!("0x{block:064x}"),
        tx_index,
        log_index,
        Address::ZERO,
        0,
        0,
        0,
        0,
        UnixNanos::default(),
        UnixNanos::default(),
    )
}

pub(crate) fn create_test_flash(
    instrument_id: InstrumentId,
    chain: Arc<Chain>,
    dex: Arc<Dex>,
    block: u64,
    tx_index: u32,
    log_index: u32,
) -> PoolFlash {
    PoolFlash::new(
        chain,
        dex,
        instrument_id,
        PoolIdentifier::from_address(Address::ZERO),
        block,
        format!("0x{block:064x}"),
        tx_index,
        log_index,
        UnixNanos::default(),
        UnixNanos::default(),
        Address::ZERO,
        Address::ZERO,
        U256::ZERO,
        U256::ZERO,
        U256::ZERO,
        U256::ZERO,
    )
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn create_test_fee_protocol_update(
    instrument_id: InstrumentId,
    chain: Arc<Chain>,
    dex: Arc<Dex>,
    block: u64,
    tx_index: u32,
    log_index: u32,
    fee_protocol0_new: u32,
    fee_protocol1_new: u32,
) -> PoolFeeProtocolUpdate {
    PoolFeeProtocolUpdate::new(
        chain,
        dex,
        instrument_id,
        PoolIdentifier::from_address(Address::ZERO),
        block,
        format!("0x{block:064x}"),
        tx_index,
        log_index,
        fee_protocol0_new,
        fee_protocol1_new,
        UnixNanos::default(),
        UnixNanos::default(),
    )
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn create_test_fee_protocol_collect(
    instrument_id: InstrumentId,
    chain: Arc<Chain>,
    dex: Arc<Dex>,
    block: u64,
    tx_index: u32,
    log_index: u32,
    amount0: u128,
    amount1: u128,
) -> PoolFeeProtocolCollect {
    PoolFeeProtocolCollect::new(
        chain,
        dex,
        instrument_id,
        PoolIdentifier::from_address(Address::ZERO),
        block,
        format!("0x{block:064x}"),
        tx_index,
        log_index,
        Address::ZERO,
        Address::ZERO,
        amount0,
        amount1,
        UnixNanos::default(),
        UnixNanos::default(),
    )
}
