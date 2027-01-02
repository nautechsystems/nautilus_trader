# Get Started with Lighter

Lighter is available through the Rust engine. You can use it from a pure Rust project, or from
Python through PyO3 bindings that expose the same Rust data and execution clients to a Python
`LiveNode`.

The shortest path is to start with public data. Once data subscriptions work, add execution
credentials and then add a strategy that can submit orders.

## Choose a setup path

| Path        | Use when                                            | First step                                 |
| :---------- | :-------------------------------------------------- | :----------------------------------------- |
| Pure Rust   | You want a compiled app with no Python runtime.     | Copy the Rust quickstart.                  |
| Python      | You want Python scripts on the Rust engine.         | Run the Python data tester.                |
| RWA example | You want Databento signal data and Lighter trading. | Read the composite market making tutorial. |

Start from these files:

- Rust quickstart: `examples/quickstarts/lighter-rust-data-client/`.
- Python data tester: `examples/live/lighter/data_tester.py`.
- RWA tutorial: [Composite market making tutorial][lighter-rwa-composite-mm].

The Rust and Python paths both use these pieces:

- `LighterDataClientConfig` selects the Lighter or Robinhood deployment, mainnet or testnet, an
  optional custom venue, and optional transport settings.
- `LighterExecutionClientConfig` adds the account ID and resolves credentials. Its account issuer
  must match the resolved venue.
- `LighterDataClientFactory` and `LighterExecutionClientFactory` register clients with `LiveNode`.
- `DataTester` and `ExecTester` provide smoke-test actors before you write a custom strategy.

## Pure Rust starter

From the repository root, copy the quickstart into your own workspace. Use the Rust toolchain
version listed in its `Cargo.toml`.

```bash
cp -R examples/quickstarts/lighter-rust-data-client ~/lighter-rust-data-client
cd ~/lighter-rust-data-client
cargo run
```

This builds a `LiveNode`, registers the Lighter data client, adds a `DataTester`, and connects to
testnet public streams. Stop it with Ctrl+C.

The core setup uses builders, which fill in optional defaults for you:

```rust
let data_config = LighterDataClientConfig::builder()
    .environment(LighterEnvironment::Testnet)
    .build();

let mut node = LiveNode::builder(trader_id, Environment::Live)?
    .with_name("LIGHTER-DATA-STARTER-001".to_string())
    .add_data_client(
        None,
        Box::new(LighterDataClientFactory::new()),
        Box::new(data_config),
    )?
    .build()?;
```

After the data path works, replace the node construction above with the following block.
Keep the testnet `data_config` and add the execution client before calling `.build()`.

```rust
use nautilus_lighter::{config::LighterExecutionClientConfig, factories::LighterExecutionClientFactory};
use nautilus_model::identifiers::AccountId;

let account_id = AccountId::from("LIGHTER-001");
let exec_config = LighterExecutionClientConfig::builder()
    .account_id(account_id)
    .environment(LighterEnvironment::Testnet)
    .build();

let mut node = LiveNode::builder(trader_id, Environment::Live)?
    .with_name("LIGHTER-EXEC-STARTER-001".to_string())
    .add_data_client(
        None,
        Box::new(LighterDataClientFactory::new()),
        Box::new(data_config),
    )?
    .add_exec_client(
        None,
        Box::new(LighterExecutionClientFactory::new()),
        Box::new(exec_config),
    )?
    .build()?;
```

For execution, follow the
[account and API key setup](../integrations/lighter.md#account-and-api-key-setup), then set the
matching environment variables before connecting:

```bash
export LIGHTER_TESTNET_ACCOUNT_INDEX="123456"
export LIGHTER_TESTNET_API_KEY_INDEX="4"
export LIGHTER_TESTNET_API_SECRET="your-lighter-api-secret"
```

The deployment and environment select the credential namespace:

| Deployment | Environment | Credential prefix             |
| ---------- | ----------- | ----------------------------- |
| Lighter    | Mainnet     | `LIGHTER_*`                   |
| Lighter    | Testnet     | `LIGHTER_TESTNET_*`           |
| Robinhood  | Mainnet     | `LIGHTER_ROBINHOOD_*`         |
| Robinhood  | Testnet     | `LIGHTER_ROBINHOOD_TESTNET_*` |

Each namespace supplies `ACCOUNT_INDEX`, `API_KEY_INDEX`, and `API_SECRET`.

## Python starter

Python uses the Rust engine through PyO3. Install a Python development wheel outside a source
checkout, or build the package from source before running these examples. See
[Python installation][python-install].

The commands below use the checkout's `python/.venv` after a
[source build](../getting_started/installation.md#from-source). Run them from the repository root.
If you installed a matching wheel in a separate environment, activate it and run the scripts with
`python` in place of `uv run --project python --no-sync python`.

```bash
uv run --project python --no-sync python examples/live/lighter/data_tester.py
```

The script connects to Lighter Testnet immediately and starts streaming. The deployment,
environment, and instrument are module-level constants at the top of the file.

The Python script mirrors the Rust setup:

```python
builder = LiveNode.builder(
    "LIGHTER-DATA-TESTER-001",
    TraderId.from_str("TESTER-001"),
    Environment.LIVE,
).add_data_client(
    VENUE,
    LighterDataClientFactory(),
    LighterDataClientConfig(
        environment=LighterEnvironment.TESTNET,
        deployment=LighterDeployment.LIGHTER,
    ),
)
```

Use the execution tester only after the data tester works. Edit the `LIGHTER_DEPLOYMENT` and
`LIGHTER_ENVIRONMENT` constants in `exec_tester.py` to select the deployment and network.
The example defaults to Lighter Testnet and sets `LiveRiskEngineConfig(bypass=True)`, which skips
the risk engine's pre-trade checks.

:::warning[Execution testers can submit orders]
Both execution testers enable order submission by default. The Rust tester defaults to mainnet,
and the Python tester defaults to testnet. Set `DRY_RUN` to `true` in Rust or `True` in Python
to connect without submitting orders or sending shutdown cancel and close commands. Start on
testnet. If you test on mainnet, use the smallest accepted size. Before enabling orders, confirm
the instrument, deployment, network, account index, API key index, and credentials.
:::

```bash
uv run --project python --no-sync python examples/live/lighter/exec_tester.py
```

## Move to a strategy

The starter paths prove client wiring, subscriptions, and credential lookup. The next step is to
replace the tester with a strategy:

- Use [Write a Strategy (Rust)](write_rust_strategy.md) for a pure Rust strategy.
- Use `examples/live/lighter/nvda_composite_mm.py` for Python node wiring with the built-in
  Rust `CompositeMarketMaker` strategy.
- Use [Composite market making on Lighter RWA][lighter-rwa-composite-mm] when you need the full
  Databento signal setup.

:::danger[Account-wide cleanup defaults to Lighter Mainnet]
The `lighter-flatten` command reads `LIGHTER_DEPLOYMENT` and `LIGHTER_ENVIRONMENT` from the
environment independently of the tester constants. Set both explicitly and confirm the account.
Stop other account writers and review [Emergency account cleanup](../integrations/lighter.md#emergency-account-cleanup)
before running `cargo run --bin lighter-flatten --features examples -p nautilus-lighter`.
The tool submits one account-wide cancellation and one position-close pass. It does not confirm
or retry the requests. Verify open orders and positions afterward.
:::

[lighter-rwa-composite-mm]: ../tutorials/lighter_rwa_composite_mm.md
[python-install]: ../getting_started/installation.md#development-wheels
