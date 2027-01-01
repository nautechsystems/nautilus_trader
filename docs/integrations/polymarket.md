# Polymarket

Founded in 2020, Polymarket is a decentralized prediction market platform where traders speculate
on event outcomes by buying and selling outcome tokens.

NautilusTrader provides a venue integration for data and execution via Polymarket's Central Limit
Order Book (CLOB) API.

The adapter is implemented in Rust and exposed to Python at `nautilus_trader.adapters.polymarket`. Thus, data,
execution, signing, and WebSocket operations have the same behavior from Rust and Python.

The adapter handles order preparation and signing for several wallet configurations. This guide
covers market data, trade execution, session key administration, and Deposit Wallet position operations.

The adapter supports market data and resolution for Conditional Tokens Framework (CTF) markets with
protocol `v1` and Protocol V2 markets with protocol `v2`. Execution and account reconciliation support both
protocols. Deposit Wallet split, merge, and redeem support both protocols. Market protocol is separate
from CLOB service version `2` and the `CTFExchangeV2` signed order structure.

The market's explicit `version` selects `clobTokenIds` (JSON text) for `v1` or `positionIds` (an array of
decimal strings) for `v2`, even when both fields exist. Instrument IDs use
`<condition_id>-<selected_id>.POLYMARKET`. Missing or unknown versions are unsupported: providers skip
them, loaders reject them, and auto-load does not retry them while [waiting for CLOB metadata](#markets-awaiting-clob-metadata). See the
[Protocol V2 migration guide](https://docs.polymarket.com/migrate/polymarket-v2/api-integrations).

Order signatures and locally derived order IDs use the same validated exchange and domain:

| Market protocol | Exchange              | EIP-712 domain version |
| --------------- | --------------------- | ---------------------- |
| `v1`, standard  | CTF Exchange          | `"2"`                  |
| `v1`, neg-risk  | Neg Risk CTF Exchange | `"2"`                  |
| `v2`, either    | `ExchangeV3`          | `"3"`                  |

This selection also applies to Deposit Wallet owner and session signatures. The signed order fields,
CLOB authentication, fixed Nautilus builder attribution, and zero builder fees stay the same.
Combo products remain unsupported for execution and account reports.

## Installation

The Python package includes the Polymarket adapter. No adapter-specific extra is required.

To install the latest pre-release build:

```bash
uv pip install --pre nautilus_trader
```

To build the Python package from source, run from the repository root:

```bash
make build-debug
```

For development wheels and source-build prerequisites, see the
[installation guide](../getting_started/installation.md).

## Setup

For public market data, start with the [data tester](https://github.com/nautechsystems/nautilus_trader/blob/develop/examples/live/polymarket/data_tester.py).
CLOB trading credentials are required only for execution and PolyBolt reference prices.

Before enabling execution:

1. Identify your [wallet type](#signature-types). Set `signature_type` explicitly for a smart wallet
   and use its address as `funder`. For EOA trading, the funder must equal the signing address.
1. Create [CLOB credentials](#clob-credentials) for the signing key. Relayer and Builder keys serve
   different APIs and do not replace the CLOB key, secret, and passphrase.
1. Check the funding wallet's pUSD balance and [trading approvals](#wallets-and-accounts).
1. Put the intended instrument IDs in `load_ids` and share the provider config between data and
   execution clients. Discovery slugs alone do not [scope reconciliation](#instrument-provider-options).
1. Set both the disconnection timeout and post-stop delay at [30 seconds](#orders-capability).
   Leave [order-safety heartbeats](#order-safety-heartbeats) disabled unless the process owns all
   orders under dedicated CLOB credentials.
1. Run an execution tester in dry run first. The maintained execution examples default to dry run
   and retain risk checks. Set `DRY_RUN` to `False` in Python or `false` in Rust only when you intend
   to place real orders.

## Examples

The maintained examples are available in
[`crates/adapters/polymarket/examples`](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/adapters/polymarket/examples)
for Rust. For Python, use the Rust-native [data tester](https://github.com/nautechsystems/nautilus_trader/blob/develop/examples/live/polymarket/data_tester.py),
[execution tester](https://github.com/nautechsystems/nautilus_trader/blob/develop/examples/live/polymarket/exec_tester.py),
or [Up/Down smoke tester](https://github.com/nautechsystems/nautilus_trader/blob/develop/examples/live/polymarket/updown_smoke_tester.py).
The exec tester configurations apply the
[close precision](#exec-tester-close-residuals) needed for Polymarket market SELL orders.

## Binary options

A [binary option](https://en.wikipedia.org/wiki/Binary_option) is a type of financial exotic option contract
in which traders bet on the outcome of a yes-or-no proposition. If the prediction is correct, the trader
receives a fixed payout. Otherwise, they receive nothing. NautilusTrader represents Polymarket outcome tokens
as `BinaryOption` instruments.

Polymarket uses [pUSD](#pusd) as the collateral token for trading.

## Polymarket documentation

Use these Polymarket resources:

- [Polymarket Learn](https://learn.polymarket.com/): User guides to the platform.
- [Polymarket CLOB API](https://docs.polymarket.com/getting-started/api): Technical
  documentation for developers interacting with the Polymarket CLOB API.

## Overview

Use these Rust components together or separately for live market data and trade execution:

- `PolymarketWebSocketClient`: Low-level WebSocket API connectivity built on the Nautilus Rust
  `WebSocketClient`.
- `PolymarketInstrumentProvider`: Parsing and loading of `BinaryOption` instruments.
- `PolymarketDataClient`: A market data feed manager.
- `PolymarketExecutionClient`: A trade execution gateway.
- `PolymarketDataClientFactory`: Factory for Polymarket data clients (used by the live node
  builder).
- `PolymarketExecutionClientFactory`: Factory for Polymarket execution clients (used by the live
  node builder).
- `PolymarketPositionClient`: CTF and V2 [position operations](#position-operations),
  plus [V2 trading approval submissions](#setting-smart-wallet-allowances) subject to Relayer policy.
- `PolymarketSessionKeyClient`: Owner-operated session authorization, listing, and revocation.

:::note
Python users configure live nodes through the exported configuration and factory classes, and call
position operations through `PolymarketPositionClient` and session administration through
`PolymarketSessionKeyClient`. The direct WebSocket, provider, data client, and execution client types
are Rust-only implementation components.
:::

## pUSD

**pUSD** is the collateral token used for trading on Polymarket. It is a standard ERC-20 token on
Polygon, backed by USDC.

The proxy contract address is
[0xC011a7E12a19f7B1f670d46F03B03f3342E82DFB](https://polygonscan.com/address/0xC011a7E12a19f7B1f670d46F03B03f3342E82DFB)
on Polygon. Direct on-chain funding wraps Polygon USDC.e (bridged USDC) into pUSD
through the [CollateralOnramp](https://docs.polymarket.com/resources/contracts).
The Bridge API can also deposit supported assets from other chains and credit pUSD
after conversion.

## Wallets and accounts

To trade on Polymarket via NautilusTrader, use a Polygon-compatible wallet, such as MetaMask.

### Signature types

Polymarket supports multiple signature types for order signing and verification:

| Signature type | Wallet type                    | Description                                                               | Use case                                                                                       |
| -------------- | ------------------------------ | ------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------- |
| `0`            | EOA (externally owned account) | Standard EIP-712 signatures from wallets with direct private key control. | **Adapter default.** Allowlisted EOA trading where the funder and signer are the same address. |
| `1`            | Proxy Wallet                   | Legacy smart contract wallet created through email or social login.       | Requires the Proxy Wallet `funder` address.                                                    |
| `2`            | Safe Wallet                    | Legacy Gnosis Safe wallet created with an external browser wallet.        | Requires the Safe Wallet `funder` address.                                                     |
| `3`            | Deposit Wallet                 | ERC-1271 smart wallet used for new Polymarket account wallets.            | Requires the Deposit Wallet `funder`; API credentials stay bound to the signer.                |

:::info
Polymarket uses Deposit Wallets for account wallets deployed on or after May 4, 2026. Direct EOA
trading requires an allowlisted EOA. See the Polymarket
[wallet and authentication guide](https://docs.polymarket.com/trading/wallets-auth) for the account
types and setup flows.
:::

NautilusTrader defaults to signature type 0 (EOA). Set `signature_type` to use another supported
wallet type. Client construction rejects malformed funder addresses, EOA funders that differ from
the signing address, and smart-wallet funders that are absent or equal to the signing address.

Environment variables supply a single wallet address per trader instance. To use multiple wallets,
configure separate execution client instances.

Fund your wallet with pUSD before submitting orders. An unfunded wallet produces the
"not enough balance or allowance" API error.

Starting with the [December 29, 2026 maintenance window](https://docs.polymarket.com/changelog/predictions#dec-29-only-maximum-pusd-approvals-will-be-accepted)
(15:00 to 16:00 UTC), CLOB BUY orders require the maximum pUSD allowance (`2^256 - 1` in base
units) for each required spender. The CLOB rejects lower allowances even when the wallet balance
and allowance cover the order and fees. A maximum approval lets that contract spend the funding
wallet's pUSD without an allowance cap until the wallet changes or revokes the approval.
Confirm the funding wallet and spender before explicitly authorizing the grant.

### Setting EOA allowances

Without arguments, the allowance command submits CTF approvals from the EOA signer. Use this mode
only when the funding wallet is the signer (`PolymarketSignatureType::Eoa`). Fund the EOA with POL
for gas, set `POLYMARKET_PK`, and run:

```bash
cargo run -p nautilus-polymarket --features allowances --bin polymarket-set-allowances
```

The command grants maximum pUSD and CTF operator approvals to the CTF Exchange, Neg Risk CTF Exchange,
and `NegRiskCtfCollateralAdapter`. For CTF negative-risk trading, submit two additional approvals
from the EOA. Grant the separate Neg Risk Adapter a maximum pUSD allowance and set it as a
Conditional Tokens operator. See the explicit Neg Risk Adapter calls in
[Polymarket's trading approvals](https://docs.polymarket.com/trading/wallets-auth#set-up-trading-approvals)
and submit them using the [EOA flow](https://docs.polymarket.com/trading/wallets-auth#set-up-eoa-trading).
The command uses `https://polygon.drpc.org` by default. Set `POLYGON_RPC_URL` to use another Polygon
RPC endpoint. Run it again if Polymarket changes the required contracts.

The command grants approvals only. It does not revoke approvals for contracts that are no longer targets.
Treat revocation as a separate on-chain operation. Before submitting it, confirm that no remaining redemption
or settlement flow needs the legacy approval.

For Polymarket Protocol V2 markets, grant the maximum pUSD allowance to `ExchangeV3`
and approve it as a `PositionManager` operator:

```bash
cargo run -p nautilus-polymarket --features allowances --bin polymarket-set-allowances -- --v2-pusd-max
```

For EOA use of either V2 flag, leave `POLYMARKET_FUNDER` unset or set it to the signing EOA that
holds the funds. Both flags grant `ExchangeV3` operator approval on `PositionManager` for all
V2 positions in that wallet. Before the cutover, an EOA can use `--v2-pusd-limit <amount>` to cap
`ExchangeV3` pUSD spending:

```bash
cargo run -p nautilus-polymarket --features allowances --bin polymarket-set-allowances -- --v2-pusd-limit 5
```

BUY fills and fees consume that allowance. Running the command again replaces the remaining limit.
Before submitting a BUY, [refresh and verify the allowance](#refreshing-and-verifying-allowances).
Check that the remaining limit covers the order and fees. The CLOB rejects orders above the limit.
From the cutover, use the maximum allowance for CLOB BUYs.

The adapter uses available pUSD to size market BUYs and leaves room for taker fees.
See [Balance calculation](#balance-calculation) for how the adapter tracks available pUSD.

### Setting smart-wallet allowances

Submit approvals from the smart-wallet funder that holds the assets. The allowance command's
default mode submits CTF approvals from the signer. With a distinct funder, `--v2-pusd-max` exits
before submission and directs you to Polymarket's wallet flow.

Use [Polymarket's trading approval flow](https://docs.polymarket.com/trading/wallets-auth#set-up-trading-approvals).
For a Deposit Wallet, the signer authorizes an ordered `WALLET` batch submitted through the Relayer.
For Proxy and Safe Wallets, use Polymarket's SDK to submit the wallet-specific approval payload.
Authorize any additional CTF Neg Risk Adapter approvals from the same funding wallet.

Grant V2 trading permissions separately from CTF approvals. V2 BUYs require the `ExchangeV3`
pUSD allowance. V2 SELLs require `ExchangeV3` operator approval on
`PositionManager`. Grant [Router permissions](#inputs-and-approvals) separately for V2 position
operations. [AutoRedeemer permission](https://docs.polymarket.com/migrate/polymarket-v2/contract-integrations#enable-v2-automatic-redemption)
is optional, does not schedule redemption, and is not required to trade.

:::warning
The Relayer rejects bounded Deposit Wallet ExchangeV3 approvals with HTTP 400, including
`approve_v2_trading` in Rust and Python. With `POLYMARKET_FUNDER` set to an address different from
the signer, `--v2-pusd-limit` also attempts this bounded Relayer path and requires
[Relayer credentials](#relayer-credentials). Wallet verification refuses Proxy and Safe funders.
The adapter submits only the requested bounded amount and propagates the Relayer rejection.
Authorize the maximum grant separately through Polymarket's wallet flow.

A rejected submission blocks further position operations for that wallet in the same process, even
if the client is recreated. Follow [submission recovery](#recover-an-unknown-submission) before
restarting; a restart does not cancel a signed batch.
:::

### Refreshing and verifying allowances

After the approval transaction confirms, refresh the CLOB cache. Rust callers can use
`PolymarketClobHttpClient::update_balance_allowance` with `AssetType::Collateral` for pUSD. Use
`AssetType::Conditional` with a CTF token ID or `AssetType::ConditionalV2` with a V2 position ID.
The V2 wire value is exactly `CONDITIONAL-V2`. Every request also needs the maker's signature type.
The authenticated request maps to
`GET /balance-allowance/update`. Use `PolymarketSignatureType::Poly1271` for a Deposit Wallet.

The balance-allowance endpoint has two decoding paths:

| Path                                              | Used for                                             | Allowance handling                                                                                                                                                             | Meaning of success                                                                 |
| ------------------------------------------------- | ---------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------- |
| `PolymarketClobHttpClient::get_balance_allowance` | Reading spender allowance evidence.                  | Requires the plural `allowances` map; rejects a missing map, a non-null legacy singular value, malformed or non-canonical keys, and semantic duplicates such as case variants. | Balance plus an unambiguous map; required targets and amounts still need checking. |
| Internal balance-only projection                  | Account state refresh and market-buy fee adjustment. | Ignores allowance fields; its return type cannot expose or grant approval authority.                                                                                           | Balance only; required CLOB spender approvals remain unproven.                     |

Use the strict map for approval decisions. It rejects ambiguous spender data. After refreshing,
read it with the same asset type, token ID where applicable, and signature type (`0` EOA, `1` Proxy,
`2` Safe, `3` Deposit Wallet). API credentials authenticate the signer. Check the balance and
permissions for the maker that holds the assets, using the configured funder for a smart wallet.

Use the [Polygon contract addresses](https://docs.polymarket.com/resources/contracts) to find the
required entries. Whenever you verify a maximum grant, including `ExchangeV3` for a Deposit Wallet,
check the refreshed pUSD entry for the full `uint256` maximum. Starting at the cutover, verify the
maximum for every required pUSD spender before placing BUYs.
For SELLs, check the required operator entries in the refreshed conditional map for that token.

| Market            | Required pUSD spenders                     | SELL operator approvals               |
| ----------------- | ------------------------------------------ | ------------------------------------- |
| Protocol V2       | `ExchangeV3`                               | `ExchangeV3` on `PositionManager`.    |
| Standard CTF      | CTF Exchange                               | CTF Exchange on Conditional Tokens.   |
| Negative-risk CTF | Neg Risk CTF Exchange and Neg Risk Adapter | Both contracts on Conditional Tokens. |

Rust callers can use `EXCHANGE_V3`, `CTF_EXCHANGE`, and `NEG_RISK_CTF_EXCHANGE` from
`signing::eip712`. Compare spender keys by EVM address and parse allowance strings as `uint256`
base-unit values.

If the CLOB map omits a required entry, check `allowance(wallet, spender)` on the pUSD contract or
`isApprovedForAll(wallet, operator)` on the matching token ledger. Resolve any discrepancy with the
CLOB before trading.

A [missing-approval rejection](https://docs.polymarket.com/resources/error-codes#post-order)
identifies a spender to check. An HTTP 400 for a batch rejects every order in that request.
NautilusTrader leaves approval grants to the operator and does not retry the rejected batch.

### Account balances

#### Balance calculation

Refreshes use the venue-reported pUSD total and calculate locks from local state:

- **Reservations**: Open BUY orders for this account, valued at cached limit prices and remaining quantities.
  Excludes submitted orders awaiting acceptance and orders absent from the execution cache.
- **Unsettled spend**: Known BUY fill notional and commission that the venue total may still include.

SELL orders reserve outcome tokens without locking pUSD. Locked collateral is capped at the total;
free balance equals total minus locked, following the [balance model](../concepts/accounting.md#balance-model).

#### Unsettled BUY spend

Each refresh deducts uncovered BUY spend from free balance.

The **snapshot** is a reference balance and time, set by the first applied refresh. It resets to the venue
total while no BUY spend is pending and can adjust when fills release.

Locks release through either path:

- **Confirmed settlement**: At refresh start, the adapter records confirmed pending fills. If any exist, it
  updates the CLOB balance cache, then reads the venue total. After both requests succeed, it releases only
  recorded fills that remain confirmed, even if credits hide their debit. Stale responses and failed
  refreshes leave locks unchanged.
- **Balance decrease**: Other pending spend releases together once the total's drop from the snapshot covers
  its combined amount. Until then, only uncovered spend stays locked. Confirmed releases are subtracted from
  the observed decrease; the remainder reduces other locks, including on later unchanged refreshes.

**Voids**:

- A void immediately removes its fill's locked spend. Cumulative revisions remove only the increase.
- The voided amount still counts toward the decrease needed to release other open spend. Voids of never-locked
  fills do not raise this threshold.
- When no open spend remains, the next refresh releases the voided amount and updates the snapshot.

**Excluded fills**: No lock applies to:

- Fills first applied from terminal REST evidence, including confirmed fill reports: this evidence is
  admitted only after confirmation.
- Reconciled fills more than 15 seconds older than the snapshot, or received before any snapshot.
- Fills that reconciliation infers from an order or position report: their generated trade IDs never match a
  venue confirmation.

#### Refresh timing

- **Startup**: At connect, the adapter seeds reservations from the execution cache. The initial refresh
  precedes startup reconciliation; discovered orders affect the next refresh.
- **Order events**: Core order events, including reconciled events, update reservations and unsettled spend.
  Account balances change only on refresh, not on each event.
- **Triggers**: Refreshes run at connect, on account queries, after finalized trade updates or user
  `auto_redeem` events, and on user WebSocket reconnect. They do not request open orders.
- **Reconnect and reset**: Transport reconnect preserves unsettled BUY spend; reset clears it.
- **Response ordering**: The adapter discards responses superseded by a newer refresh or invalidated by an
  execution-client reconnect or reset. A user WebSocket reconnect retains in-flight refreshes;
  a newer refresh still wins.

:::warning
**These balances are estimates.** HTTP responses and order events can reflect different times.
They do not guarantee funds are reserved before submission.

Timing effects include:

- **Credits**: Collateral credits, including own SELL settlement, can hide BUY debits. Uncovered spend stays
  locked until one of the release paths above succeeds.
- **Other debits**: An unrelated debit can release spend before the fill drains.
- **Voids**: An amount that never leaves the venue total can keep its shortfall locked while other
  unsettled spend remains open.
- **REST confirmations**: A confirmation inside the drain window can report terminal REST BUY spend as free
  until a later refresh.
- **Inferred fills**: Spend from an inferred BUY fill that the venue total still includes shows as free until
  the total drains.
- **Queued fills**: A refresh applied before a queued fill is processed can leave it locked after the
  total has already drained.

The adapter does not lock matched spend from another client on the same funder, or from a fill it
has not yet received.
:::

## API keys

### CLOB credentials

The execution client requires CLOB L2 credentials. Create or derive them with Polymarket's
[API authentication flow](https://docs.polymarket.com/getting-started/api#authentication). The
adapter provides a command that reads `POLYMARKET_PK` and prints the created or derived credentials:

```bash
cargo run -p nautilus-polymarket --bin polymarket-create-api-key --features examples
```

Set the returned values as:

- `POLYMARKET_API_KEY`
- `POLYMARKET_API_SECRET`
- `POLYMARKET_PASSPHRASE`

The credentials authenticate the private-key signer, not a proxy or Deposit Wallet funder. The data
client requires them only for [PolyBolt reference-price subscriptions](#polybolt-reference-prices).

### Relayer credentials

Deposit Wallet approvals, split, merge, and redeem operations require a Relayer API key. Create one under
Settings > API Keys > Relayer API Keys, as described in
[Connect your account](https://docs.polymarket.com/trading/wallets-auth#connect-your-account), then set:

- `POLYMARKET_RELAYER_API_KEY`
- `POLYMARKET_RELAYER_SIGNER_ADDRESS`

`POLYMARKET_RELAYER_SIGNER_ADDRESS` is the signer address shown when the Relayer key is created.
The position client also reads `POLYMARKET_PK` and `POLYMARKET_FUNDER`.

### Builder credentials

Session authorization and revocation require Builder credentials approved for the session-key API.
These are separate from the Relayer API key used for position operations. Follow Polymarket's
[session-key requirements](https://docs.polymarket.com/trading/session-keys), and keep these values
in the owner's administration environment:

- `POLYMARKET_BUILDER_API_KEY`
- `POLYMARKET_BUILDER_API_SECRET`
- `POLYMARKET_BUILDER_PASSPHRASE`

### Deposit Wallet verification

Construction fails when the funder equals the signing address. Before signing, the position client:

- Checks the current and legacy Deposit Wallet addresses predicted by the canonical Polygon factory.
- Requires deployed wallet code and verifies that the signer owns the wallet.
- Reads the signed nonce from the wallet's on-chain counter.

Polygon RPC defaults to `https://polygon.drpc.org`. Pass `base_url_rpc` to the
`PolymarketPositionClient` constructor to use another trusted Polygon endpoint. Rust callers use `with_rpc_url`.

## Session keys

Session keys let a separate signer trade for a Deposit Wallet without giving the trading runtime
its owner's private key. The adapter supports CLOB-scoped authorization. See Polymarket's
[session-key documentation](https://docs.polymarket.com/trading/session-keys) for venue eligibility
and Builder approval requirements.

### Administer access

Run `PolymarketSessionKeyClient` in the **owner's administration environment**, using a single
administration process per wallet. Before authorizing a session:

- Supply the owner private key, owner CLOB credentials, Builder credentials, and Deposit Wallet address
  explicitly. The client does not read environment variables itself.
- Generate and securely store the session keypair separately. Pass only its public address to the
  authorization method.
- Confirm that no batch for the wallet from [any submitter](#submission-coordination) can still execute.

The Python example reads credentials from the administration process's environment and passes them
into the client:

```python
import os

from nautilus_trader.adapters.polymarket import PolymarketSessionKeyClient
from nautilus_trader.adapters.polymarket import PolymarketSessionKeyClientConfig

admin = PolymarketSessionKeyClient(
    PolymarketSessionKeyClientConfig(
        private_key=os.environ["POLYMARKET_PK"],
        api_key=os.environ["POLYMARKET_API_KEY"],
        api_secret=os.environ["POLYMARKET_API_SECRET"],
        passphrase=os.environ["POLYMARKET_PASSPHRASE"],
        builder_api_key=os.environ["POLYMARKET_BUILDER_API_KEY"],
        builder_api_secret=os.environ["POLYMARKET_BUILDER_API_SECRET"],
        builder_passphrase=os.environ["POLYMARKET_BUILDER_PASSPHRASE"],
        funder=os.environ["POLYMARKET_FUNDER"],
    ),
)

# Use the public address derived from the separately stored session private key.
session_address = os.environ["SESSION_ADDRESS"]

# Run these calls from an async function in the administration process.
key = await admin.authorize_session_key(session_address)
keys = await admin.list_session_keys()
```

Optional configuration:

- `base_url_http` overrides the production CLOB endpoint.
- `base_url_relayer` overrides the production Relayer endpoint.
- `proxy_url` configures an HTTP or HTTPS proxy for both clients.

The Rust example provides the same authorization and listing operations:

```bash
cargo run -p nautilus-polymarket --example polymarket-session-keys -- authorize "$SESSION_ADDRESS"
cargo run -p nautilus-polymarket --example polymarket-session-keys -- list
```

Each administration method has a specific completion condition:

| Method                  | Successful return requires                                                      |
| ----------------------- | ------------------------------------------------------------------------------- |
| `authorize_session_key` | On-chain confirmation; registry matches the address, CLOB scope, and expiration |
| `list_session_keys`     | Validated active, unexpired registry entries                                    |
| `revoke_session_key`    | On-chain confirmation; key absent from the active registry                      |

#### Expiration

Authorizations expire after 4,315 hours, matching the official SDK's wire value. Polymarket describes
this period as 180 days, but its raw example and SDK use a value five hours shorter. The returned
`valid_until` is the exact expiration in Unix seconds.

#### Recover an interrupted operation

After an authorization or revocation times out, encounters a transport failure, or is cancelled,
retry with the **same operation, same address, and same client**. The client retains the signed
request and idempotency key and rejects a different mutation until the pending operation resolves.

Keep the client alive until the operation resolves: pending requests are held in memory.
Unresolved-outcome errors include the idempotency key and any known transaction ID for diagnosis.

If a change is rejected or fails, its signed batch may still execute. The client refuses a new authorization
until the wallet nonce advances past that batch. If the nonce does not advance,
[reconcile outstanding batches](#reconcile-before-retrying), then authorize from a new client. A rejected or failed
change does not block a revocation.

:::warning
Signed session-key batches have a **600-second deadline**. If an unaccepted request expires, retrying cannot
create a fresh batch, and the client remains blocked. Reconcile the registry and Relayer outcome
before creating a new client. The same reconciliation is required after a process restart.
In both cases, also [reconcile outstanding batches](#reconcile-before-retrying) from all submitters, including the
interrupted change's own: a new change can sign the same nonce. Position client batches have a longer default
deadline of 1,800 seconds. Do not wait to [revoke a key that may be exposed](#revoke-or-rotate-access).
:::

### Configure session trading

Create or derive CLOB credentials with the **session private key**, using the existing
[CLOB credential workflow](#clob-credentials). Session mode requires:

- Explicit session credentials and `funder`. It does not fall back to owner credentials from the environment.
- `PolymarketSignatureType.Poly1271`. Other wallet signature types are rejected.

:::info
Keep owner and Builder credentials outside the trading runtime.
:::

In this example, `session_private_key` is the separately stored session key, and
`session_api_key`, `session_api_secret`, and `session_passphrase` are its returned CLOB credentials:

```python
from nautilus_trader.adapters.polymarket import PolymarketExecutionClientConfig
from nautilus_trader.adapters.polymarket import PolymarketSignatureType
from nautilus_trader.adapters.polymarket import PolymarketSignerType

execution = PolymarketExecutionClientConfig(
    signer_type=PolymarketSignerType.Session,
    signature_type=PolymarketSignatureType.Poly1271,
    private_key=session_private_key,
    api_key=session_api_key,
    api_secret=session_api_secret,
    passphrase=session_passphrase,
    funder=deposit_wallet_address,
)
```

Existing configurations default to `PolymarketSignerType.Owner`.

#### Reconciliation and restarts

Orders, trades, and notifications are scoped to the session's activity. Reconciliation requires the session
API key to match order ownership. A shared wallet address alone does not establish ownership.

Session cancel-all cancels known order IDs rather than using wallet-wide market cancellation.
Mass status contains session orders and fills but omits wallet-wide positions. Direct position queries
return an error because wallet holdings cannot establish a session's position.

Configure the node accordingly:

- **Position checks**: Set `LiveExecutionEngineConfig.position_check_interval_secs=None` to disable
  periodic position checks for the node.
- **History across restarts**: Configure [cache database persistence](../concepts/cache.md#database-configuration)
  and keep `load_cache=True` to retain order and fill history.

### Revoke or rotate access

Rotate keys from the administration environment. Coordinate outstanding orders and reconciliation
before switching credentials: **a new session does not inherit visibility into an old session's orders**.

If a key may be exposed, revoke it immediately, using a new administration client if the current one is blocked by an
unresolved change. Repeat the revocation if it fails. For a routine revocation, first confirm that no
batch for the wallet from [any submitter](#submission-coordination) can still execute.

To revoke a key, use the administration client created above, from an async function:

```python
await admin.revoke_session_key(session_address)
```

Or run the Rust example:

```bash
cargo run -p nautilus-polymarket --example polymarket-session-keys -- revoke "$SESSION_ADDRESS"
```

:::warning
Expired or revoked permissions cause venue rejections. A live transport connection does not prove
that authorization remains active.
:::

## Position operations

`PolymarketPositionClient` splits pUSD into complete outcome-token sets, merges complete sets back
to pUSD, and redeems resolved CTF and V2 positions. It also exposes [V2 trading approval submissions](#setting-smart-wallet-allowances),
which Relayer policy blocks for bounded Deposit Wallet limits.
The client supports Deposit Wallet (`PolymarketSignatureType::Poly1271`) only. Safe, Proxy, and EOA paths are not available. The client does not deploy wallets, batch
unrelated calls, size a merge to `"max"`, or redeem positions automatically. Combo products and directional
bucket positions are unsupported.

### Inputs and approvals

Each split, merge, or redeem call verifies the public CLOB market's explicit protocol, condition ID,
and `neg_risk` value.
CTF calls use the standard or negative-risk collateral adapter. V2 calls use
[Router and PositionManager](https://docs.polymarket.com/migrate/polymarket-v2/contract-integrations)
with verified binary, negative-risk, or directional threshold position IDs. Callers do not supply contract addresses.

- **Condition IDs**: Both protocols require a `0x` prefix. CTF requires a 32-byte value. V2 accepts native
  31-byte IDs or 32-byte IDs with a zero final byte. Nonzero padding is rejected before narrowing.
- **Split and merge amounts**: Positive pUSD decimals exactly representable at six decimal places, with no
  rounding. Amounts use pUSD units, never base units. `"max"` is not accepted.
- **CTF redemption**: `redeem_positions(condition_id)` redeems both binary index sets `[1, 2]` without
  an amount argument.
- **V2 redemption**: `redeem_position(condition_id, outcome_index, amount)` redeems an explicit positive
  share amount exactly representable at six decimal places, with no rounding. The index is the position
  ID's final byte (`0` or `1`), independent of CLOB token-array order. The CTF redeem-both call refuses V2.

`redeem_positions_batch(condition_ids)` prepares a nonempty list of CTF conditions and attempts one
ordered wallet submission. Standard and negative-risk conditions can share a batch. Order and duplicates
are preserved; callers choose the batch size and deduplication policy. No supported numerical maximum is
established. A preparation error submits nothing and logs the failing condition and zero-based index at
WARN, while returning the original error. A V2 condition prevents the entire submission.
Replace the illustrative condition IDs below with actual CTF market IDs.

```rust tab="Rust"
let condition_a = "0x1111111111111111111111111111111111111111111111111111111111111111";
let condition_b = "0x2222222222222222222222222222222222222222222222222222222222222222";
let transaction = client.redeem_positions_batch(&[condition_a, condition_b]).await?;
let outcome = transaction.wait().await?;
```

```python tab="Python"
condition_a = "0x" + "11" * 32
condition_b = "0x" + "22" * 32
transaction = await client.redeem_positions_batch([condition_a, condition_b])
outcome = await transaction.wait()
```

The handle reports one Relayer outcome for the batch. Subcall rollback depends on the effective wallet
implementation; verify its behavior and Relayer acceptance before relying on a batch size or atomicity.
Existing [submission coordination](#submission-coordination) applies, including blockage after rejected
or uncertain submissions. Reducing the batch size does not make resubmission safe. Retain all per-call
intent records for the wallet/nonce when [recovering a submission](#recover-an-unknown-submission);
these logs are not a durable journal.

Split spends the specified pUSD amount and creates that amount of each outcome. Merge consumes the specified
amount of each outcome and returns pUSD. V2 redemption burns only the selected outcome amount and returns
its PositionManager payout. A valid zero losing payout is redeemable; a reverted or unavailable payout
read prevents submission. For negative-risk markets, the payout read can reflect a derived result without
an individual condition-resolution event. Refresh wallet balances after confirmation.

**Approvals are not submitted automatically.** Grant them from the Deposit Wallet before submitting:

| Operation       | CTF collateral adapter approval       | V2 Router approval                 |
| --------------- | ------------------------------------- | ---------------------------------- |
| Split           | Spend the wallet's pUSD.              | Spend the wallet's pUSD.           |
| Merge or redeem | Act as a Conditional Tokens operator. | Act as a PositionManager operator. |

V2 calls check balances and Router permissions on the Deposit Wallet holding the assets before submission.
Merge checks both outcome balances. CTF and ExchangeV3 trading approvals do not authorize Router.
Router pulls inputs from the wallet and returns outputs in the same transaction; no pre-transfer is needed.

Grant Router permissions from the Deposit Wallet through the venue's
[contract integration](https://docs.polymarket.com/migrate/polymarket-v2/contract-integrations).
PositionManager operator approval covers **all V2 holdings**, without a per-position amount limit.
A pUSD approval sets the remaining Router allowance; splits consume it.

The CTF approval plan in `polymarket-set-allowances` includes `NegRiskCtfCollateralAdapter` and
omits `CtfCollateralAdapter`. The command's default mode submits CTF approvals from the EOA.
Its V2 mode requests ExchangeV3 trading permissions. Grant CTF and Router position-operation
permissions separately.
Use the [wallet and authentication flow](https://docs.polymarket.com/trading/wallets-auth)
to grant CTF position-operation approvals from the Deposit Wallet.

### Submit and wait

The following example shows a split submission. Replace the illustrative condition ID with the
market's actual condition ID before running it.

```python
from decimal import Decimal

from nautilus_trader.adapters.polymarket import PolymarketPositionClient

condition_id = "0x" + "11" * 32
client = PolymarketPositionClient()
transaction = await client.split_position(condition_id, Decimal("1"))
outcome = await transaction.wait()
```

`split_position` and `merge_positions` take a condition ID and a positive pUSD `Decimal` for either protocol.
To redeem V2 shares, set `v2_condition_id` to the market's actual condition ID:

```rust tab="Rust"
use rust_decimal::Decimal;

let transaction = client.redeem_position(v2_condition_id, 1, Decimal::new(25, 2)).await?;
let outcome = transaction.wait().await?;
```

```python tab="Python"
transaction = await client.redeem_position(v2_condition_id, 1, Decimal("0.25"))
outcome = await transaction.wait()
```

`approve_v2_trading` requests a positive, bounded pUSD allowance. The Relayer rejects that request.
Use the [smart-wallet approval flow](#setting-smart-wallet-allowances) for trading.
After a successful Relayer submission, each method returns a `PolymarketPositionTransaction`.
Call `wait()` once to poll until a `PolymarketPositionOutcome` is available.
A second `wait()` on the same Python handle raises. The
handle retains its `transaction_id` after waiting starts, including after cancellation or an error.

### Outcomes and errors

| `PolymarketPositionOutcome.status` | Meaning                             |
| ---------------------------------- | ----------------------------------- |
| `confirmed`                        | Relayer reported `STATE_CONFIRMED`. |
| `failed`                           | Relayer reported `STATE_FAILED`.    |
| `invalid`                          | Relayer reported `STATE_INVALID`.   |

Every outcome exposes `transaction_id`. Confirmed and failed outcomes expose `transaction_hash` when the
Relayer supplies one. Invalid outcomes always return `None`. Failed and invalid outcomes also expose
`error_msg` when the Relayer supplies one.

#### Submit errors

An HTTP rejection raises before a transaction handle exists. A timed-out submit or a success response with no
`transaction_id` also raises. The on-chain outcome is unknown.

The client **does not retry submissions**.

#### Wait timeout

The default is 120 seconds, checked between polling requests. An in-flight request or polling delay can extend
the elapsed time. A timeout raises an error naming the Relayer transaction ID. The terminal state remains
unknown. Python does not expose the Rust wait-timeout or poll-interval setters.

#### Response validation

Relayer redirects are rejected, and polling rejects a response whose transaction ID differs from the
submitted ID.

### Submission coordination

Position clients in the same process share submission state for each wallet. A later operation requires a matching
terminal Relayer result and an advanced wallet nonce, or an automatic [expiry check](#expiry-checks)
after the signed deadline passes on a finalized Polygon block. A failed or invalid operation that does not
advance the nonce remains blocked until then.

After signing, the client records a reservation before sending the batch. An HTTP rejection, timeout,
cancellation, or response without a transaction ID then blocks further operations for that wallet, even
if the client is recreated. Failures before that reservation, such as invalid amounts or failed wallet
verification, do not create a new block. An HTTP status alone does not prove that a signed batch cannot
execute.

:::warning
Do not restart and blindly retry an unknown submission. A process restart clears local submission state but
does not cancel a signed transaction. Use a single submitting process per wallet. Coordination does not extend
across processes, external wallet tools, or `PolymarketSessionKeyClient`. Do not start a session-key change or a
position operation while the other is in progress or its signed batch can still execute: both can sign the same
nonce, and at most one of those batches can execute. Exception: do not wait to
[revoke a session key that may be exposed](#revoke-or-rotate-access).
:::

### Recover an unknown submission

#### Retain the submission record

Enable and retain INFO logs before submitting position operations. Before each submit request, the
client emits a `Deposit Wallet submission` record containing:

- Wallet address, reserved nonce, and signed deadline (Unix seconds).
- Operation, target contract, and value.
- Unsigned calldata identifying the condition and, for split, merge, or V2 redemption, the amount.
  V2 redemption also includes the outcome index.

The record excludes signatures and credentials, but contains trading intent. Restrict access to retained logs.
Keep the transaction ID from the returned handle when available.

:::warning
Logging is not a durable transaction journal. Disabled logging or a process crash can leave no
retained record, preventing safe recovery without further evidence.
:::

#### Reconcile before retrying

1. **Stop submissions.** Include other processes and external wallet tools using the wallet.
1. **Reconcile outstanding batches for the wallet across all submitters before resuming operations.** Stopping a
   submitter, such as a separate session-key process, does not cancel a batch it already signed. If that batch uses the
   wallet's next nonce, a new position operation can sign a competing batch even after the original operation executed.
   Resume only after confirming from finalized state that each batch executed or can no longer execute. The session-key
   client does not log its batches. If a [session-key change](#recover-an-interrupted-operation) did not confirm, its
   batch can no longer execute once a finalized block timestamp is more than 600 seconds after the latest time that
   the signing host's clock showed before submissions stopped, provided the contract
   [enforces the signed deadline](#expiry-checks).
1. **Establish whether the operation executed.** Find the submission record and any Relayer
   transaction ID. Match the intended wallet, target, and calldata against finalized on-chain
   transaction receipts and effects. A successful HTTP response, a Relayer failure, or an advanced
   nonce alone does not establish whether the intended operation executed. If it executed, do not
   repeat it; once the finalized nonce is also above the reserved nonce, the batch can no longer execute and a restart
   unblocks the wallet. Before any restart, resolve any other submission or session-key change in the process, for any
   wallet, because a restart clears their state.
1. **Keep the wallet blocked while execution remains unknown.** To reconcile by expiry, perform all
   the [expiry checks](#expiry-checks) below. If the nonce advanced, inspect the transaction that
   consumed it instead of assuming failure.
1. **Prove that retrying is safe before restarting to retry.** Establish that the intended operation did not execute.
   Also establish that the original signed batch can no longer execute. If the record is missing, the RPC
   cannot provide consistent finalized state, or contract behavior is unverified, resolve the uncertainty with
   Polymarket before retrying.

#### Expiry checks

The signed deadline is 1,800 seconds after signing by default. Rust callers can change this with
`with_deadline_secs`. Longer deadlines delay expiry-based recovery. A `wait()` timeout does not shorten the
signed deadline or cancel the batch.

First verify that the deployed wallet contract enforces the signed deadline and consumes its nonce
when a batch executes. Then read the wallet's `nonce()` with `eth_call` at a finalized Polygon block
and obtain that same block's timestamp. Finally, read `nonce()` again at the `latest` block. Require all three:

- The nonce at the finalized block equals the reserved nonce.
- The finalized block timestamp is strictly after the signed deadline.
- The nonce at the `latest` block still equals the reserved nonce, so no later transaction has consumed it.

Elapsed local time is insufficient. An advanced nonce requires inspection of the transaction that consumed it.
It does not establish failure.

When blocked by an unknown submission or by a terminal `STATE_FAILED` or `STATE_INVALID` submission whose
nonce has not advanced, the client automatically runs this check on the next operation using
`eth_getBlockByNumber("finalized", false)`, a canonical `eth_call` pinned to that block's hash, and one at `latest`.
It releases the expired reservation only when all three conditions hold and fails closed on RPC errors or a
changed nonce, including one that changes during the check. It does not run this check while the Relayer still
reports a non-terminal state, such as after a `wait()` timeout. Manual verification remains necessary in that
case, across process restarts, or for unverified contracts.
Consult the [Polymarket contract registry](https://docs.polymarket.com/resources/contracts) when identifying
the deployed contracts and the [JSON-RPC reference](https://ethereum.org/en/developers/docs/apis/json-rpc/)
for block-specific calls.

## Configuration

Configure signing and authentication through these parameters or their environment-variable fallbacks:

| Parameter     | Environment variable    | Purpose                                                      |
| ------------- | ----------------------- | ------------------------------------------------------------ |
| `private_key` | `POLYMARKET_PK`         | Wallet key used to sign orders according to `signature_type` |
| `funder`      | `POLYMARKET_FUNDER`     | pUSD funding wallet address                                  |
| `api_key`     | `POLYMARKET_API_KEY`    | CLOB L2 API key                                              |
| `api_secret`  | `POLYMARKET_API_SECRET` | CLOB L2 API secret                                           |
| `passphrase`  | `POLYMARKET_PASSPHRASE` | CLOB L2 API passphrase                                       |

In owner mode, omit a parameter or pass `None` to read its environment variable. An explicitly supplied
empty or whitespace-only value fails configuration validation; it never selects an environment fallback.
Nonblank overrides apply per field, so keep the private key and CLOB credentials matched. Session
mode requires explicit credentials and a funder. CLOB L2 credentials authenticate the private-key signer. For
`POLY_1271`, the Deposit Wallet remains the `funder`. It is not the L2 authentication address.

:::tip
Use environment variables to supply credentials without embedding them in client configuration code.
:::

Instrument loading also has two common controls:

- `auto_load_missing_instruments` (default `True`): Subscribe and request commands for uncached
  instruments trigger an ad-hoc Gamma API load. When disabled, subscribing to an uncached instrument
  returns an error. See [Runtime instrument loading](#runtime-instrument-loading).
- `auto_load_debounce_ms` (default `100`): Window in milliseconds for coalescing concurrent auto-load
  requests into a single batched Gamma call.

### Troubleshooting setup

| Symptom                        | Check                                      | Action                                                                                                   |
| ------------------------------ | ------------------------------------------ | -------------------------------------------------------------------------------------------------------- |
| Blank-override error           | Explicit config value                      | Omit the field or pass `None` for environment fallback.                                                  |
| Authentication rejection       | CLOB key, secret, passphrase, and signer   | Use the three credentials created for the signing key.                                                   |
| Signature rejection            | Wallet type and funder                     | Match `signature_type` to the funding wallet; use the signer address for EOA mode.                       |
| Balance or allowance rejection | Funding wallet and approvals               | Check pUSD, outcome-token balances for sells, and the required spender approvals.                        |
| Empty discovery                | Instrument IDs, slugs, and market protocol | Check that IDs and slugs identify existing protocol `v1` or `v2` markets.                                |
| Unmapped reconciliation record | Execution provider scope                   | Set `load_ids` for the instruments this node should reconcile and share the config with the data client. |

See Polymarket's [error reference](https://docs.polymarket.com/resources/error-codes) for venue errors.

## Data capability

Polymarket supports live `L2_MBP` order book deltas, quotes, trades, and resolution
`InstrumentStatus`/`InstrumentClose` events. Instrument definitions are published by bootstrap,
configured refreshes, on-demand loading, single-instrument requests, new-market discovery, and
tick-size changes.

Implemented data hooks accept compatible instrument lists for subscribe and unsubscribe:

- Intent and reconcile operations run per member.
- Uncached IDs enter the debounced Gamma loader.
- The WebSocket pool sends per token; list delivery does not reduce venue messages.

### Data request completion

The following cases produce a [failed completion](../concepts/actors.md#historical-completion)
with the original request ID:

- An error in `request_instrument`, `request_instruments`, `request_book_snapshot`, or
  `request_trades`.
- Cancellation of one of those requests or a [manual resolution request](#manual-resolution-requests)
  during graceful shutdown.

The client rejects these requests once shutdown starts and accepts them again after reconnecting.

## Orders capability

Polymarket supports the order types and instructions below.

:::tip
For Polymarket live execution, set both the disconnection timeout and post-stop delay to 30
seconds with `with_timeout_disconnection_secs(30)` and `with_delay_post_stop_secs(30)`. The delay
allows residual order and cancellation events to arrive before disconnection. Execution disconnect
finishes inside that timeout and does not wait out the HTTP timeout for an in-flight command.
:::

A cancel that is still in flight when disconnect finishes leaves the order `PENDING_CANCEL`. The
adapter emits neither `OrderCanceled` nor `OrderCancelRejected`. The venue may or may not have
applied the cancel. Startup reconciliation on the next run resolves it. A strategy cancel does not,
because the order is already pending cancel. Other in-flight submit and modify commands stop on the
same bound, and an unconfirmed one stays unresolved.

### Order types

| Order type             | Binary options | Notes                                                                     |
| ---------------------- | -------------- | ------------------------------------------------------------------------- |
| `MARKET`               | ✓              | **BUY orders require quote quantity**, SELL orders require base quantity. |
| `LIMIT`                | ✓              | BUY orders accept base or quote quantity; SELL orders require base.       |
| `STOP_MARKET`          | -              | *Not supported by Polymarket*.                                            |
| `STOP_LIMIT`           | -              | *Not supported by Polymarket*.                                            |
| `MARKET_IF_TOUCHED`    | -              | *Not supported by Polymarket*.                                            |
| `LIMIT_IF_TOUCHED`     | -              | *Not supported by Polymarket*.                                            |
| `TRAILING_STOP_MARKET` | -              | *Not supported by Polymarket*.                                            |

### Quantity semantics

Polymarket interprets order quantities differently depending on the order type, side, and
`quote_quantity` setting:

- **Limit orders with `quote_quantity=False`** interpret `quantity` as the number of conditional
  tokens (base units).
- **Limit BUY orders with `quote_quantity=True`** interpret `quantity` as pUSD collateral.
- **Market BUY** orders interpret `quantity` as quote notional in **pUSD**.
- **Market SELL** orders use base-unit quantities.

Quote-sized limit SELL orders are not supported. The adapter denies them before submission. It also
denies any limit order whose base or quote quantity truncates to zero at the two-decimal signing
boundary.

#### Limit BUY example

For limit BUY orders with `quote_quantity=True`:

- The adapter truncates collateral to cents, signs it as the maker amount, and derives shares at
  the market's amount precision.
- It updates the local order to the signed share quantity before processing the venue response.
- The signed amounts must preserve the limit price exactly. Otherwise, the adapter rejects the
  order before HTTP. For example, 10.00 pUSD at 0.33 is not representable, while 9.90 pUSD at
  0.33 produces exactly 30 shares.

To cap a limit BUY by collateral, set `quote_quantity=True`:

```python
# Limit BUY with quote quantity (spend $10 pUSD at a limit price of 0.50)
order = strategy.order_factory.limit(
    instrument_id=instrument_id,
    order_side=OrderSide.BUY,
    quantity=instrument.make_qty(10.0),
    price=instrument.make_price(0.50),
    time_in_force=TimeInForce.GTC,
    quote_quantity=True,
)
strategy.submit_order(order)
```

#### Market BUY example

For market BUY orders, **quote quantity is required**: set `quote_quantity=True`. The adapter converts
the quote amount (pUSD) to the signed base-unit share amount before posting to the CLOB. The
Polymarket execution client denies base-denominated market buys to
prevent unintended fills. A market BUY submitted with a base-denominated quantity can execute far
more size than intended.

```python
# Market BUY with quote quantity (spend $10 pUSD)
order = strategy.order_factory.market(
    instrument_id=instrument_id,
    order_side=OrderSide.BUY,
    quantity=instrument.make_qty(10.0),
    time_in_force=TimeInForce.IOC,  # Maps to Polymarket FAK
    quote_quantity=True,  # Interpret as pUSD notional
)
strategy.submit_order(order)
```

### Execution instructions

| Instruction   | Binary options | Notes                                                |
| ------------- | -------------- | ---------------------------------------------------- |
| `post_only`   | ✓              | Supported for limit orders with `GTC` or `GTD` only. |
| `reduce_only` | -              | *Not supported by Polymarket*.                       |

### Time-in-force options

Polymarket calls the `POST /order` field `orderType`. In NautilusTrader, this maps to
`TimeInForce`. The valid combinations depend on the Nautilus order type:

| Nautilus TIF | Polymarket `orderType` | Nautilus order scope | Notes                                                     |
| ------------ | ---------------------- | -------------------- | --------------------------------------------------------- |
| `GTC`        | `GTC`                  | `LIMIT` only         | Good-Til-Cancelled; rests on the book.                    |
| `GTD`        | `GTD`                  | `LIMIT` only         | Good-Til-Date; rests until expiration, fill, or cancel.   |
| `FOK`        | `FOK`                  | `LIMIT` or `MARKET`  | Fill the full size immediately or cancel the whole order. |
| `IOC`        | `FAK`                  | `LIMIT` or `MARKET`  | Fill available size immediately and cancel the remainder. |

Polymarket uses `FAK` (Fill-And-Kill) for the semantics NautilusTrader calls `IOC` (Immediate or Cancel).
Polymarket docs classify `FOK` and `FAK` as market order types, while `GTC` and `GTD` are limit order types.
For Nautilus `MARKET` orders, the adapter accepts only `IOC` and `FOK`. `GTC` and `GTD` are valid for resting
`LIMIT` orders only.

#### GTD expiry

Set `GTD` expiry at least three minutes after submission. The adapter denies a shorter expiry
before signing. It uses whole Unix seconds and accepts the exact three-minute boundary.

Polymarket reports both a user cancel and a GTD expiry as `CANCELED`. It expires the order one
minute before the supplied expiration, so the minimum effective lifetime is about two minutes. To
request an effective lifetime of N seconds, supply `now + 60 + N`, still subject to the
three-minute minimum.

On the user channel, a `CANCELED` event at or after that one-minute mark becomes `OrderExpired`.
An earlier cancel stays `OrderCanceled`. A REST-recovered cancel also stays `OrderCanceled`. The
open-order payload has an expiration, but no cancel time.

Leave `manage_gtd_expiry` false. The strategy timer fires at the stated expiration and submits a cancel. It
does not emit `OrderExpired`. A user-channel expiry already clears that timer.

If the expiry message was missed, the late cancel does not close the order. Reconciliation still has to. See
[GTD orders](https://docs.polymarket.com/trading/place-orders#limit-orders).

### Minimum order size

Read each market's `min_order_size` from its order book. Active markets commonly report five shares.
Marketable orders can also be rejected below **1 pUSD** in notional value with
`invalid amount for a marketable BUY order … min size: $1`.

The adapter leaves instrument
`min_quantity` unset because quote-sized BUY quantities use pUSD while base-sized orders use
shares. Submit still sends an undersized order for the venue to reject. Modify checks the cached
share minimum before and after cancellation. See [Order modification](#order-modification).

### Advanced order features

| Feature            | Binary options | Notes                                                   |
| ------------------ | -------------- | ------------------------------------------------------- |
| Order modification | ✓              | Adapter-managed cancel-replace for open `LIMIT` orders. |
| Bracket/OCO orders | -              | *Not supported by Polymarket.*                          |
| Iceberg orders     | -              | *Not supported by Polymarket.*                          |

### Order modification

Polymarket has no in-place modify endpoint. The execution client cancels the current venue order,
reconciles its final confirmed fills, and signs a replacement for the remaining quantity.

#### Replacement quantity and identity

`ModifyOrder.quantity` sets the absolute target for the logical order, not the replacement leg.
The replacement keeps the `ClientOrderId` and receives a new `VenueOrderId`.

The logical quantity uses the exact signed base quantity after venue precision normalization,
so it can be slightly lower than the requested target.

#### Size checks

Before canceling, the adapter subtracts filled quantity and quantity voided without reopening from
the target. A replacement below 0.01 shares produces `OrderModifyDenied`.

When cached instrument `info["min_order_size"]` is present, the adapter also emits `OrderModifyDenied` if:

- The value is not a positive decimal string.
- The signed replacement share quantity is below that minimum.
- The signed amounts needed for the minimum check cannot be derived.

A missing key skips the market minimum check. For a `FAK` or `FOK` BUY, the check uses shares
derived from the cent-truncated pUSD budget.

After cancellation, the adapter repeats the size checks on the remaining quantity. It uses the
market minimum captured at modify start, without a fresh order-book read.

Fills during cancellation can leave an undersized remainder. The adapter does not post it: it emits
`OrderModifyRejected`, and the order closes as canceled. A marketable replacement below 1 pUSD also
produces `OrderModifyRejected` after cancellation. These failures are rejections because the cancel leg
was already sent.

#### Ambiguous outcomes

The adapter submits no replacement unless the cancel response, canceled order state, and confirmed
trade totals agree.

- **Ambiguous cancel**: Retains the pending modification for venue reports or reconciliation.
  This includes a response that omits the target from both `canceled` and `not_canceled`.
- **Ambiguous replacement**: Stays in flight under its deterministic signed order hash. A later
  order update, fill, or reconciliation can establish it without a second `OrderAccepted`.
  Later modify and cancel commands remain blocked until then.

Replacement recovery state does not persist across an execution-client process restart.

### Batch operations

| Operation    | Binary options | Notes                                                                                                                               |
| ------------ | -------------- | ----------------------------------------------------------------------------------------------------------------------------------- |
| Batch submit | ✓              | The adapter uses `POST /orders` for independent limit-order batches (max 15 orders per request). See [Batch submit](#batch-submit). |
| Batch modify | -              | *Not supported by Polymarket*.                                                                                                      |
| Batch cancel | ✓              | The adapter uses `DELETE /orders`. See [Batch cancel](#batch-cancel).                                                               |

#### Batch submit

`SubmitOrderList` commands are routed to Polymarket's `POST /orders` endpoint. The endpoint accepts at most 15
orders per request (`BATCH_ORDER_LIMIT`). Larger lists are split into sequential 15-order chunks.

- Only `LIMIT` orders are batched. `MARKET` orders inside the list are routed to the
  single-order path, which signs a marketable order and submits it with `FAK` or `FOK`
  based on Nautilus `time_in_force`.
- `reduce_only` orders, quote-sized SELL orders, and `post_only` with market TIF (`IOC` or `FOK`)
  are denied before submission.
- A single eligible order uses `POST /order` with retries. Batch requests have no venue idempotency key,
  so the adapter sends them once.
- If the batch response omits a leg, that order stays submitted for reconciliation. The adapter
  registers the signed order's expected hash so later WebSocket events and cancels still resolve to
  the local order. An omitted response cannot prove that the venue rejected the order.

#### Batch cancel

`BatchCancelOrders` commands with resolved venue order IDs use Polymarket's
[`DELETE /orders`](https://docs.polymarket.com/api-reference/trade/cancel-multiple-orders)
endpoint. The adapter sends sequential chunks and chooses each new chunk from the smaller of the
endpoint's 1,000-ID limit and the signer's current cancellation burst. A signer starts with the
Standard 120-token burst, and a tier reported by one response applies to the next new chunk.

Each chunk retries independently with the same order IDs unless a lower reported tier requires smaller chunks.
A venue rejection of such a smaller chunk emits `OrderCancelRejected`, even when the earlier, larger
attempt had an unknown outcome.
Confirmed cancellations override conflicting rejection reasons for the same ID.

If a chunk fails, results from earlier completed chunks still apply. For the remaining orders:

- **Failed chunk**: A failure proven not sent emits `OrderCancelDenied`, unless an earlier sent attempt
  included the order; that cancel stays in flight. Venue rejections emit `OrderCancelRejected`, unless
  an earlier attempt for the chunk has an unknown outcome. Ambiguous failures leave cancels in flight.
- **Beyond the failed chunk**: Cancels stay in flight if an earlier, larger attempt included those orders.
- **Never attempted**: Orders receive `OrderCancelDenied` with the actual command ID and a local not-sent reason.

Each batch command retains its own UUID, including repeated targets. An unattempted command receives
a denial even if an earlier command for the same order has an unknown outcome.

In-flight cancels await reconciliation. See [Retry classification](#retry-classification).

Orders with adapter order context close from user-channel events. Orders without it, such as external orders,
receive `OrderCanceled` from the HTTP response.

`CancelAllOrders` selects its cancellation scope as follows:

| Mode    | Side filter     | Scope                                                            | Endpoint                       |
| ------- | --------------- | ---------------------------------------------------------------- | ------------------------------ |
| Owner   | None            | Selected outcome token across the execution account's strategies | `DELETE /cancel-market-orders` |
| Owner   | `Buy` or `Sell` | Matching open orders in the local cache                          | Chunked `DELETE /orders`       |
| Session | Any             | Matching open orders in the local cache                          | Chunked `DELETE /orders`       |

The owner path without a side filter sends the instrument's raw token ID as `asset_id` to
[`DELETE /cancel-market-orders`](https://docs.polymarket.com/api-reference/trade/cancel-orders-for-a-market),
even when the cache has no matches. The ID-based paths send no request without matching cached orders.
A matching order awaiting its venue order ID retains a pending cancellation, which the adapter
sends after submission resolves.

### Submit response handling

Polymarket's public documentation describes successful
[`POST /order`](https://docs.polymarket.com/api-reference/trade/post-a-new-order) responses
with `success`, `orderID`, `status`, and `errorMsg`, and documents
[API errors](https://docs.polymarket.com/resources/error-codes) as structured error responses.
It does not document statusless client exceptions or transport failures as venue rejections.

#### Successful responses

For a successful response with a non-empty `orderID`, the adapter uses `status` to choose the initial Nautilus
state. For an order with `FOK` time-in-force, it also uses `status` to decide whether the five-second REST
check is needed. The venue meanings follow Polymarket's
[order lifecycle](https://docs.polymarket.com/concepts/order-lifecycle).

| Submit `status` | Venue meaning                                | Initial Nautilus state                                         | `FOK` REST check     |
| --------------- | -------------------------------------------- | -------------------------------------------------------------- | -------------------- |
| `live`          | Resting on the book                          | `Accepted`                                                     | Kept                 |
| `matched`       | Matched immediately                          | `Accepted`                                                     | Skipped              |
| `delayed`       | Matching delay in progress                   | `Submitted` until WebSocket or REST activity proves acceptance | Kept                 |
| `unmatched`     | Delay completed without a match; now resting | `Accepted`                                                     | Kept                 |
| Absent or empty | No status supplied                           | `Accepted` unless a proven FOK/FAK error rejects it            | Kept unless rejected |

Submit `status` describes the submission outcome. `delayed` is not a market configuration signal. The
immediate match confirmed by `matched` makes the REST check unnecessary.

An absent or empty status emits `OrderAccepted` for compatibility and keeps the REST check unless
a proven unfilled `FOK` or no-match `FAK` response causes immediate rejection. For a successful
response with a non-empty `orderID`, explicit `status` takes precedence over either error string.

#### Delayed responses

A `delayed` response:

- Registers the venue order identity and fill tracking immediately and retains them independently of
  bounded replay caches. Later order queries, WebSocket events, and reconciliation reports can then
  resolve the local `ClientOrderId`.
- Leaves the order `Submitted` until a fill, order update, or REST result proves acceptance.
- Emits `OrderAccepted` before any fill, cancellation, expiry, or filled status that proves
  acceptance.
- Resolves an unfilled `FOK` directly as `OrderRejected` when REST returns `UNMATCHED`.

#### Definitive and ambiguous outcomes

Polymarket applies the shared
[command outcome policy](../concepts/execution/policies.md#command-outcomes) and
the adapter guide's
[diagnostic and strategy reason boundary](../developer_guide/adapters.md#separate-diagnostics-from-strategy-facing-reasons)
at its execution boundary.

Ambiguous failures include:

- Transport failures and timeouts.
- Retry exhaustion after an attempt with an unknown outcome.
- Response serialization or decoding failures.
- Local I/O failures.
- Server-side failures.
- HTTP 425 responses.
- HTTP 429 responses that lack CLOB signer-limiter headers.

| Outcome                                                                                   | Nautilus result             | Reason                                    |
| ----------------------------------------------------------------------------------------- | --------------------------- | ----------------------------------------- |
| `success=false`, a documented processing error, or another non-retryable client/API error | `OrderRejected`             | The response proves rejection.            |
| Single or batch `FOK`: `success=true`, no status, and the unfilled error                  | Immediate `OrderRejected`   | The venue proves it killed the order.     |
| Single or batch `IOC`/`FAK`: `success=true`, no status, and the exact no-match error      | Immediate `OrderRejected`   | The venue proves no quantity matched.     |
| Batch leg: `success=true`, empty `orderID`, and a populated `errorMsg`                    | `OrderRejected` with reason | The venue proves it rejected that leg.    |
| No `orderID` and no reason                                                                | Remains `Submitted`         | The response does not prove rejection.    |
| Any ambiguous failure                                                                     | Remains `Submitted`         | The adapter cannot determine the outcome. |
| Definitive retry error after an earlier ambiguous attempt                                 | Remains `Submitted`         | The earlier attempt may have succeeded.   |
| Local failure before `OrderSubmitted`, including market-order preparation                 | `OrderDenied`               | The adapter did not enter submission.     |
| Local failure after `OrderSubmitted` proving no POST was sent                             | `OrderRejected`             | The adapter entered submission.           |

Market-order preparation includes balance and book lookups, price and fee checks, signing, and order-ID
calculation. Preparation failures emit `OrderDenied` without `OrderSubmitted` or `POST /order`. After
preparation succeeds, the adapter emits `OrderSubmitted` before it attempts the POST.

Local denials format the strategy-facing reason from `OrderDeniedReason`. The leading token is the
stable code, such as `VALIDATION_FAILED` or `UNSUPPORTED_ORDER_TYPE`.

The proven unfilled `FOK` and no-match `FAK` responses resolve as immediate rejections. The `FOK` response
skips the REST check. After an ambiguous single-order attempt, a later HTTP error or decoded rejection does
not prove that the first attempt failed. An accepted response carrying the matching valid order ID confirms
the deterministic signed order. A rejection does not, even with a matching ID.

#### Error reasons

Diagnostic errors retain the HTTP status and transport or rate-limit context. Strategy-facing rejections use
the venue reason for HTTP status, rate-limit, and exchange errors. Other failures use the bounded error
description.

The adapter normalizes response reasons as follows:

- Reads the first non-blank string from `error`, then `errorMsg`.
- Collapses whitespace and control characters, decoding invalid UTF-8 lossily first.
- Uses `empty response body` for an empty body and a bounded fallback for plain-text or malformed responses.
- Uses an HTML title when available, or visible text otherwise.

Reasons are limited to 512 characters, including the literal `... [truncated]` marker and its
preceding space.

On single and batch submit responses, the exact normalized reason `order_version_mismatch` becomes
`Polymarket CLOB order format mismatch; expected CTFExchangeV2 orders`. Other submit response reasons
remain unchanged after normalization.

The venue reports a post-only crossing as `invalid post-only order: order crosses book`. Only that exact
normalized reason sets `OrderRejected.due_post_only=true`. Other post-only errors remain ordinary rejections.

#### Retry classification

Retry-managed requests (single-order submits and cancels, cancel-market requests, and batch-cancel
chunks) use the configured backoff for retryable responses. When a 425 or 429 response carries a numeric
`Retry-After`, the retry waits at least that delay. If that wait does not fit in the remaining
180-second retry budget, the retries stop with that response.

**Local rate-limit waits**: The [per-signer limits](#per-signer-clob-trading-limits) can hold a
request before the adapter sends it. This applies to retry-managed requests and to batch
`POST /orders` requests.

- **HTTP timeout**: The wait does not count against `http_timeout_secs`, which applies to each
  request after the adapter sends it.
- **Retry budget**: The 180-second retry budget also limits the wait. If the wait cannot end before
  the budget expires, the adapter fails the request at once without sending it.
- **Submit**: A submit that fails this way emits `OrderRejected`. It remains `Submitted` if an earlier
  attempt has an unknown outcome.
- **Cancel**: A cancel that fails this way emits `OrderCancelDenied`. It stays in flight if an earlier
  attempt has an unknown outcome, or if an earlier sent batch attempt included the order.
- **Modify**: A cancel leg that fails this way emits `OrderModifyDenied`, and the order stays open. A
  replacement that fails this way emits `OrderModifyRejected`, and the order closes as canceled.
- **Sent requests**: If the budget expires while a sent retry-managed request awaits its response, the
  submit remains `Submitted` and the cancel stays in flight. Only `http_timeout_secs` limits a sent
  batch `POST /orders` request.

| HTTP status                          | Retried | Submit result       | Notes                                                                                                                                |
| ------------------------------------ | ------- | ------------------- | ------------------------------------------------------------------------------------------------------------------------------------ |
| 425                                  | Yes     | Remains `Submitted` | Too Early does not prove rejection.                                                                                                  |
| 429 with CLOB signer-limiter headers | Yes     | `OrderRejected`     | Requires `Poly-RateLimit-Remaining`, `Poly-RateLimit-Reset`, or `Poly-RateLimit-Tier`. An earlier unknown attempt stays `Submitted`. |
| 429 without those headers            | Yes     | Remains `Submitted` | Cloudflare or another hop may have seen the request.                                                                                 |
| 503 post-only refusal                | No      | `OrderRejected`     | Applies to `SubmitOrder` IOC limits. Earlier unknown attempts or unresolved venue evidence trigger reconciliation.                   |
| Other 5xx                            | Yes     | Remains `Submitted` | The command may already have been applied.                                                                                           |
| 400, 401, 403, 404                   | No      | `OrderRejected`     | Non-retryable client or API error.                                                                                                   |

The post-only refusal must say `post-only mode: only post-only orders and cancels are allowed` in
plain text or in JSON `error` or `errorMsg`. JSON can also include the `post_only_mode` code and a
retry delay. See Polymarket's [restricted trading modes](https://docs.polymarket.com/trading/matching-engine).

A malformed successful submit response also remains unknown and enters reconciliation instead of
becoming a terminal rejection.

Cancel classification uses the same evidence classes. A non-retryable client or API error, or a final
429 with signer-limiter headers, emits `OrderCancelRejected`. A local failure that proves the adapter
never sent the cancel emits `OrderCancelDenied`. HTTP 425, 429 without signer-limiter headers, and 5xx
leave the cancel in flight. After an earlier attempt with an unknown outcome, a later rejection or local
failure also leaves the cancel in flight, except after a tier-driven split in a
[batch cancel](#batch-cancel).

#### Unknown-outcome reconciliation

For an unknown outcome, the adapter:

- Derives the expected Polymarket order hash from the signed EIP-712 order when possible and caches
  it as the `VenueOrderId`. Later WebSocket events and reconciliation reports attach to the local
  `ClientOrderId` instead of becoming external orders.
- Applies the signed quote-to-base quantity update for a quote-quantity market BUY.
- Defers a pending cancel until the expected venue order ID is known.
- Registers fill tracking under that venue order ID.

**Order and trade reads**:

The adapter reads the order and its trades from REST, retrying with backoff capped at 30 seconds
until the venue state is known. Terminal trades apply through the settlement records first, then the
order status accepts the order and releases its fills. The status waits while any trade is still
provisional or while confirmed trades do not yet cover the venue's matched quantity.

`QueryOrder` commands made while a signed submission awaits acknowledgement use the same settlement path.
They apply venue trade IDs directly, so buffered WebSocket trades and the later submit response do
not repeat acceptance or count the same fill twice.

**Report gating**:

Reports that cover the order or its instrument fail until that read applies or reading stops, so
reconciliation does not infer fills from partial venue state.

**Read timeout**:

Reading stops after 10 minutes without applying the venue state. The adapter logs a warning, lifts
the report gate, and leaves the order `Submitted`.

If the local order closes before recovery completes, the adapter cancels any venue order still
reported as live or delayed. Recovery then requires a terminal order read and trade evidence covering
its matched quantity. Cancellation alone does not establish that no fill occurred. Failed or empty
reads and the 10-minute timeout do not end this recovery, even if a late fill reopens the local order.

:::warning
If the local order closes before submission recovery completes, an empty venue order lookup keeps its report
gate closed indefinitely. This blocks reports for that order, its instrument, and the whole account while the
venue keeps returning an empty lookup. Fills that the engine cannot apply remain visible through the
settlement report gate.
:::

### Position management

| Feature              | Binary options | Notes                                                                                       |
| -------------------- | -------------- | ------------------------------------------------------------------------------------------- |
| Query positions      | ✓              | Data API user positions, excluding resolved balances.                                       |
| Split, merge, redeem | ✓              | CTF (`v1`) and V2 through Deposit Wallets; see [Position operations](#position-operations). |
| Position mode        | -              | Binary outcome positions only.                                                              |
| Leverage control     | -              | No leverage available.                                                                      |
| Margin mode          | -              | No margin trading.                                                                          |

### Order querying

| Feature              | Binary options | Notes                          |
| -------------------- | -------------- | ------------------------------ |
| Query open orders    | ✓              | Active orders only.            |
| Query order history  | ✓              | Limited historical data.       |
| Order status updates | ✓              | Real-time order state changes. |
| Trade history        | ✓              | Execution and fill reports.    |

### Contingent orders

| Feature            | Binary options | Notes                                                                     |
| ------------------ | -------------- | ------------------------------------------------------------------------- |
| Order lists        | -              | Independent order batches exist, but linked contingency semantics do not. |
| OCO orders         | -              | *Not supported by Polymarket*.                                            |
| Bracket orders     | -              | *Not supported by Polymarket*.                                            |
| Conditional orders | -              | *Not supported by Polymarket*.                                            |

## Precision limits

Polymarket enforces different precision constraints based on tick size and `orderType`.
Every Polymarket `BinaryOption` uses a canonical `price_precision` of 4, independent of its active
tick size. Limit order signing uses the instrument's `price_increment`. Market order signing uses
the tick from the same book snapshot that sets the crossing price and derives amount precision
from that tick. The adapter denies the order if the snapshot has no tick.

Binary option instruments typically support up to six decimal places for amounts with a 0.0001 tick size.
The signing rules also depend on the venue order type.

### Market order types: FAK and FOK

The direct maker amount is limited to **two decimal places**. The computed taker amount uses the market tick
decimals plus two size decimals. A limit order submitted with `FAK` or `FOK` must also satisfy this stricter
market-order amount validation. The venue rejects values that are valid for a resting order but not for that
market-order type.

#### Base-sized limit BUY orders

`quantity` is the nominal share quantity at the limit price. With `FAK` or `FOK`, Polymarket spends
a pUSD maker budget, so price improvement can return more shares.

When `quantity * price` is not an exact cent amount, the adapter truncates that budget to two
decimal places. It signs the share quantity derived from that budget, rounded down to the market
amount precision, so the order can match at the limit price. It updates the local order to that
signed quantity before posting. This applies to single and batch submissions.

For example, buying 75.82 shares at 0.999 signs a 75.74 pUSD budget and 75.81581 shares. Rounding
the shares up to 75.81582 would put the signed price below 0.999 and prevent matching at that price.

For both these immediate BUYs and market BUYs, the signed amount ratio must remain strictly below
the limit plus 0.0001, the finest supported tick. This prevents matching at a higher legal price even
if the market tick becomes finer after signing. The adapter blocks unsafe orders before signing. Immediate
limit BUYs emit `OrderSubmitted` followed by `OrderRejected`; market BUYs emit `OrderDenied`.

A later fill can still raise the quantity to the actual matched size. A budget that truncates to
zero is denied before signing.

#### Collateral-sized limit BUY orders

The adapter truncates the direct maker amount to cents. The computed share amount uses the market tick
decimals plus two size decimals. The signed integer amounts must preserve the requested limit price
exactly after this quantization.

### Resting limit order types: GTC and GTD

Resting orders allow more flexible precision based on market tick size.

### Tick size precision hierarchy

| Tick size | Tick decimals | Size decimals | Amount decimals |
| --------- | ------------- | ------------- | --------------- |
| 0.1       | 1             | 2             | 3               |
| 0.01      | 2             | 2             | 4               |
| 0.005     | 3             | 2             | 5               |
| 0.0025    | 4             | 2             | 6               |
| 0.001     | 3             | 2             | 5               |
| 0.0001    | 4             | 2             | 6               |

#### Tick validation

- The adapter validates tick size before signing. A base-sized limit `FAK` or `FOK` BUY whose cent
  budget truncates to zero is denied before signing. See
  [Base-sized limit BUY orders](#base-sized-limit-buy-orders).
- The adapter requires instrument tick sizes to be exactly representable at four decimals. It rejects
  instrument definitions and tick-size events that do not meet this requirement. A rejected event leaves the
  current tick active.
- Tick decimals control signing and amount precision. They do not change the instrument's canonical
  four-decimal price precision.
- Base-sized resting `GTC` and `GTD` limit orders and all SELL orders keep their tick-derived amount
  precision. Collateral-sized limit BUYs use cents for the direct maker amount and tick-derived
  precision for the computed share amount.
- The adapter rejects limit prices outside the current market's `[tick_size, 1 - tick_size]`
  interval before signing.
- The published `BinaryOption` advertises `min_price` and `max_price` equal to `tick_size` and
  `1 - tick_size`, so consumers that clamp to the instrument bounds stay within that accepted range.
- Market-order precision limits include two decimals for the sell size plus tick-derived bounds
  for the computed amount.
- Tick sizes can change dynamically during market conditions, particularly when markets become one-sided.

### Tick size change handling

When a market's tick size changes (`tick_size_change` WebSocket event), old
book levels can be invalid on the new grid (for example `0.505` fits a `0.001`
tick but not a `0.01` tick). To keep old-grid prices out of the new epoch, the
adapter treats the change as a book epoch transition:

1. Publish the updated `BinaryOption` with the new `price_increment`, canonical four-decimal
   `price_precision`, and tick-relative `min_price`/`max_price` bounds.
1. Drop the local order book for the instrument.
1. Gate incremental `price_change` book deltas on a fresh snapshot and request recovery.
1. Resubscribe the market until the venue replays a snapshot.
1. Reseed the book from the snapshot and resume normal processing. A replacement snapshot's
   prices must fit the new grid. If it reports a tick, that tick must match. Otherwise the
   snapshot must be no older than the tick change. When the adapter discards the baseline, including
   on reconnect or delta unsubscription, it checks the next snapshot against the same grid.
   After reseeding, it still rejects off-grid frames that are no newer than the replacement snapshot
   until it publishes a newer book update.

Trade ticks and the instrument update flow through unchanged. Quote handling follows
`drop_quotes_missing_side`: when enabled, quote ticks require both bid and ask prices. When disabled, missing
sides use Polymarket boundary prices with zero size. The adapter can keep quotes flowing during the gap by
reading `best_bid` and `best_ask` from each `price_change`. During the grid check, reported quote
prices must fit the new grid and bounds. Quotes are serialized with tick publication, so a quote
published after the instrument update uses the new bounds.

Gamma supplies the initial tick for a new instrument. Once the adapter caches the instrument,
Gamma refreshes keep its current tick while other market metadata can change. A WebSocket
`tick_size_change` updates the tick immediately. The adapter ignores older events by venue timestamp.

Gamma can report a tick late or early. Until a token gets a `tick_size_change` or a confirmed CLOB
check, the latest accepted `book` snapshot that reports a tick corrects the cached one if the
snapshot's prices fit. This includes quote-only and trade-only subscriptions. The adapter publishes
the updated instrument, then reseeds an active book in full from the same snapshot. It ignores
older tick changes and CLOB checks, and rejects stale snapshots and off-grid frames that are no
newer than that snapshot. At the same millisecond, a different snapshot tick requires a higher
sequence in the same epoch or a new publisher epoch.

After a `tick_size_change` (even one that matches the current tick) or a confirmed CLOB check,
snapshots no longer change the tick, because an older one could undo the change. A token that then
misses another change while disconnected or unsubscribed keeps its old tick, and its book and quotes
can stay unavailable, until the CLOB check below succeeds. The check needs two Gamma refreshes that
report the new tick, which takes one to two hours by default.

A token can change grids before its first subscription or during a disconnect. If Gamma keeps
reporting the same different tick for 10 minutes, the next live refresh checks the token against
the CLOB `GET /book` endpoint. When the book reports the same tick as Gamma and is at least as
recent as the last known tick change or accepted snapshot tick, the adapter publishes the recovered
tick. It requests a fresh snapshot for an active book and also checks the first snapshot if the book
subscribes later.
The adapter ignores tick changes at or before the CLOB book's venue timestamp and rejects
snapshots older than that timestamp. A different tick, stale reply, or failed lookup keeps the
cached tick and starts another 10-minute wait.
A WebSocket tick update, snapshot tick correction, or Gamma refresh that reports the cached tick
clears the pending check.
Bulk requests can return the cached tick while a CLOB check is pending. Filters see the same tick
that the adapter publishes.

A data-client reset starts a new generation. The next connect fetches the configured instruments from
Gamma again, so each token's initial tick reflects the current market rather than the original load.

## Trades

Trades on Polymarket can have the following statuses:

- `MATCHED_NOT_BROADCASTED`: The orders matched before an on-chain transaction was broadcast.
- `MATCHED`: Trade has been matched and sent to the executor service. The executor submits it as
  a transaction to the Exchange contract.
- `MINED`: Trade is observed to be mined into the chain, and no finality threshold is established.
- `CONFIRMED`: Trade has achieved strong probabilistic finality and was successful.
- `RETRYING`: Trade transaction has failed (revert or reorg) and is being retried/resubmitted by the operator.
- `FAILED`: Trade has failed and is not being retried.

`CONFIRMED` and `FAILED` are terminal. The other statuses are provisional: the trade can still
succeed or fail.

### Taker fill prices

When a taker trade includes a complete `maker_orders` collection, the adapter combines the
executions into one taker fill using its [trade ID](#trade-id-derivation). It derives the fill price
from the quantity-weighted average of the executions. The same calculation applies to REST fill
reports and user WebSocket fills.

Same-token matches use the maker price directly. For complementary outcomes in the same binary
market, a maker price `p` corresponds to a taker price of `1 - p`: BUY No can match BUY Yes through
minting, and SELL No can match SELL Yes through merging.

For example, buying 40 No shares against 35 Yes shares at `0.008` and 5 Yes shares at `0.006`
gives effective No prices of `0.992` and `0.994`:

```text
notional = 35 * 0.992 + 5 * 0.994 = 39.690
average fill price = 39.690 / 40 = 0.99225
```

The reported price can therefore carry more decimal places than the instrument's order price
precision. This represents historical executions and does not change the tick size for new orders.
See [Numeric precision](#numeric-precision) for the settlement amount check.

If `maker_orders` is empty, the adapter uses the existing top-level size and price calculation.
A nonempty collection must account for the complete taker quantity and contain consistent
counterparty evidence; invalid evidence does not fall back to the top-level price.

### Settlement updates

Once a trade is initially matched, subsequent status updates arrive through the user WebSocket. The execution
adapter tracks each trade's venue settlement separately from whether the engine has applied each of the
account's fills. It emits each fill and each correction at most once.

For an order this client submitted in the current WebSocket session, the adapter emits one
`OrderFilled` at the first provisional status it receives, usually `MATCHED`. It treats later
provisional statuses as settlement updates without emitting another fill. `CONFIRMED` records
finality and refreshes the account. Matched WebSocket fills retain the raw trade fields in the
`info` field of the `OrderFilled` event.

:::warning[Verify sellable inventory]
In V1 and V2, `OrderFilled` does not guarantee sellable inventory. Before selling or closing newly
bought shares, verify that the funding wallet's conditional-token balance covers the SELL quantity
to avoid an insufficient-balance rejection. For execution tests, also wait for `CONFIRMED`.
:::

:::warning[Redact fill metadata]
`OrderFilled.info` can expose API-key identifiers in `owner`, `trade_owner`, and nested maker-order
owners. Before logging or exporting fills, select only needed fields or redact these identifiers,
including those inside nested JSON.
:::

#### Settlement admission and evidence

Valid maker fills for orders submitted in the current uninterrupted user-stream session can apply
before terminal REST confirmation. [RFC #4876](https://github.com/nautechsystems/nautilus_trader/issues/4876)
defines the settlement contract:

- **Complete maker trades**: Admission on both transports requires positive quantities on distinct
  maker orders whose sum equals the trade size. Invalid stream payloads apply no legs and quarantine
  the trade until targeted terminal REST evidence passes the same check.
- **Scoped and failed evidence**: For maker-side trades, order-scoped reports validate only the selected
  owned legs and retain the provider-completeness assumption. `FAILED` evidence validates identity
  without fill economics. Existing [settlement faults](#settlement-faults) still apply to omitted local fills.
- **Unbound declines**: A declined fill or void without a bound settlement leg logs an error without
  faulting the client. Core reconciliation and duplicate [applied unbound fills](#unbound-fills) can
  produce these declines. This preserves cancellations and unrelated settlement corrections;
  bound declined effects retain their trade fault policy.

**Provider evidence**: In the [16 November CTF captures](https://github.com/nautechsystems/nautilus_trader/issues/4876#issuecomment-6916171699),
two trades each include two owned maker orders and other participants. REST and user-stream messages
contain the same maker sets, and matched quantities sum to the trade size. Earlier sampled REST legs
also agree with on-chain events. For three sampled trades, participating credentials return the trade,
while authenticated non-participating credentials return an empty success; an account filter does not
widen access. This supports the [trades API's authenticated-user scope](https://docs.polymarket.com/api-reference/trade/get-trades).

**Remaining limits**:

- **Completeness**: The quantity check assumes the provider reports the trade-wide size and each
  participant's matched amount accurately. Protocol V2, negative-risk markets, owned legs on both
  outcomes, partially filled owned legs, and multi-bucket trades remain unverified by these captures.
  REST alone does not prove completeness. Invalid REST evidence leaves the trade
  [quarantined](#failed-trades-and-rest-resolution).
- **Fee authority**: Historical fees need a match-time schedule or actual charged amount, supported by
  fee-bearing executions and attributable balance changes. The sampled maker trades establish neither
  historical nor first-admission taker fee authority. See [Fee basis across instrument updates](#fee-basis-across-instrument-updates).

Dedicated settlement signals and metrics remain deferred pending a concrete consumer. Share sanitized
evidence for unsampled cases or historical fees in the RFC. Identify the market protocol and trade
status, remove credentials, and preserve ownership relationships with consistent aliases. Existing
captures and read-only queries suffice; no new trades are requested.

#### Failed trades and REST resolution

A WebSocket `FAILED` update never voids a fill by itself. The adapter quarantines a trade and reads
it by ID from the authenticated REST trades endpoint (`GET /data/trades`) when:

- The WebSocket reports `FAILED`.
- WebSocket evidence contradicts retained original venue evidence, including after the engine applies
  a fill, such as changed fill values or a missing owned order.
- A trade message fails validation.

The first read starts immediately. Until REST returns a terminal status, the adapter retries after
500 ms, doubling the delay up to 30 seconds, so a long `RETRYING` period leaves the trade quarantined.

Only valid terminal REST evidence resolves a quarantined trade. A repaired WebSocket replay
with the same trade ID cannot release quarantine, even with status `CONFIRMED`.

An invalid commission emits no fallback fill and applies no owned leg. Apply the Polymarket exception in
[TC-E89](../developer_guide/spec_exec_testing.md#tc-e89-websocket-commission-failure) when testing recovery.

The first terminal REST result is final. Another REST read starts for a contradictory WebSocket status or
conflicting retained original venue evidence, including after application. Reconstructed and report-routed
legs do not receive that stream comparison. A later read never reverses the first terminal result.

**REST `FAILED` result**:

The adapter emits one `OrderFillVoided` for each fill the engine applied, including a fill the engine
applies after the result arrives, and refreshes the account. Fills the adapter had not yet emitted
are never emitted. The correction does not relist the failed quantity, but it preserves any
maker-order remainder that was already working. An execution-complete order becomes `VOIDED`.

**REST `CONFIRMED` result**:

The adapter emits any of the account's fills that the engine has not applied, using the REST trade
values, and refreshes the account.

#### Reconnects and restarts

Cached venue-leg fills are restored at the instrument's size precision, not the precision
of the submitted quantity. An integer-sized order such as `5` can therefore retain a
`0.200000` partial fill across restart, including after cancellation. Targeted order
reconciliation uses the same precision. Recovery still rejects quantities that cannot be
represented exactly; it does not round or rewrite persisted orders or fills.

A provisional status applies a fill only when the trade and all of the account's orders in it
belong to the current uninterrupted WebSocket session. The stream does not replay updates missed
while disconnected, so after a reconnect the adapter reads from REST:

- **New trades on existing orders**: the adapter quarantines them until REST reports `CONFIRMED` or
  `FAILED`. This also applies after a restart to orders restored from the cache, so fills on a
  resting order can lag the venue until on-chain confirmation.
- **Provisionally applied trades**: the adapter reads each by ID. `CONFIRMED` keeps the fill and
  `FAILED` voids it. Reports touching these trades fail until the read returns.
- **Trades matched while disconnected**: the adapter reads each open order it submitted or restored from the
  cache, and each order whose submit was in flight and succeeds after the reconnect. It reads the order and
  the account's trades in its market. It applies each unseen trade exactly once with the REST values.
  The WebSocket and reconciliation drive order status. Fills on orders adopted from the venue
  arrive through reconciliation.

The adapter reads at most 10 orders per resolution pass, retrying each with backoff capped at 30
seconds. Reports touching an order fail until none of its trades is provisional and confirmed trades
cover the venue's matched quantity. Reading stops after 10 minutes without that evidence, which also
lifts the report gate.

On connect, the adapter reconstructs applied fills and voids from cached order events. The restored
application state lets the adapter recognize a replayed fill and prevent a duplicate.

#### Unbound fills

Maker fills and NEX taker fills reconstructed from reports can carry only
[composite leg IDs](#trade-id-derivation). An accepted NEX taker fill report supplies the venue
trade ID for its leg, including a matching fill restored from cache. Otherwise, the adapter keeps
an applied fill unbound until a validated user WebSocket trade update or targeted terminal REST
result matches its leg ID. A missing venue trade ID alone does not fault or disconnect the client.

Retaining an unbound leg does not establish venue settlement or authorize another fill or void. The
normal settlement and fault rules apply when venue evidence arrives.

#### Settlement faults

A trade enters a hard fault when its venue outcome and the engine's state cannot be reconciled:

- A later terminal REST result differs from the first one.
- The engine declines a fill the adapter emitted, unless REST already reported `FAILED`.
- The engine declines a correction void, so the applied fill cannot be reversed.
- REST `CONFIRMED` values contradict an applied fill, or the terminal REST result omits one of the
  account's fills that the engine applied.

**Fills and reconciliation**:

A hard-faulted trade admits no further fills or voids, except the one void owed for a fill applied
after REST reported `FAILED`. The adapter logs the fault at error level, refreshes the account, and
blocks reconciliation for the trade (see [settlement precedence](#settlement-precedence)) until the
client resets or the node restarts.

The adapter publishes no dedicated quarantine or settlement-fault event or metric.

**Submissions**:

A hard fault blocks new single and batch orders and cancel-replace modifications for the account.
The client stays connected for cancellations, account refreshes, and required correction voids.
Quarantine alone does not block submissions.

Rejections identify the account, faulted trade, and cause. A fault during modification can leave the
old order canceled without a replacement. In-flight requests can still complete; unknown submission
outcomes require reconciliation. The block survives reconnects and stop/start. Reset the client or
restart the node to clear it.

**Quantity and cancellation**:

A hard fault withholds the terminal quantity normalization and FAK remainder cancellation that
confirmation would authorize. The confirmed venue outcome stays in place, and an applied fill keeps
its quantity, price, and commission apart from that owed void. A cancellation, expiry, or rejection
that the venue reports still applies. One inferred from a `MATCHED` underfill does not.

**Settlement records**:

The adapter keeps settlement records and unbound legs for the lifetime of the execution client. Adding
an entry beyond the combined limit of 100,000 entries after connect faults the client closed: it reports
disconnected and refuses new commands until restart. Entries rebuilt from the cache on connect do not
count toward this limit.

### Trade ID derivation

Public `last_trade_price` events carry no venue trade ID. The adapter hashes the asset ID, side,
price, size, and venue timestamp, then appends a zero-based occurrence number for that hash.
For a repeated hash, the same data client assigns suffixes `-0`, `-1`, and so on, including when
the venue resends a message. Each data client keeps one counter per observed hash across WebSocket
reconnects and clears them when it disconnects. Gateways that observe the same occurrences for a
hash assign the same IDs. Playing back stored ticks preserves their assigned IDs.

Execution fills use the same IDs in REST reconciliation and the user WebSocket, so fills deduplicate
across sources and replays:

- **Taker fills**: A NEX trade ID with 64 hex digits and a `0x` prefix uses a composite of the
  trade ID and the taker venue order ID. Other venue trade IDs must fit within 36 characters and
  keep their original value.
- **Maker fills**: Combine the venue trade ID with the maker venue order ID, because one trade can
  fill several of the user's resting orders.

For historical Data API trades, the loader uses
`{transaction_hash[-24:]}-{token_id[-4:]}-{seq:06d}` to distinguish fills in one transaction.

## Instrument metadata

`BinaryOption.event_id` contains the Gamma parent event ID. The provider's
[event-based discovery](#instrument-provider-options) and `PolymarketDataLoader.from_event_slug` use the
enclosing event. Direct market loading uses the unique ID in the market's `events` array. Missing or ambiguous
relationships leave `event_id` unset. Both outcome instruments share the same event ID.

### Live metadata

Live instruments retain the complete received Gamma market JSON string in `info["gamma_market"]`, including
unknown fields and nested events, tags, and series when returned by Gamma. Event-based discovery also
retains the enclosing response in `info["gamma_event"]`, including its full `markets` array.

Outcome instruments discovered from the same event snapshot share its JSON allocation, including across cache clones.
Rust callers can borrow the string with `info.get_str("gamma_event")` and iterate with `info.borrowed_entries()`.
Indexing, `&Params` iteration, and the read-only `IndexMap` interface materialize and cache owned values.
Python values and serialized contents stay the same; deserialization does not retain allocation sharing.
Normalized metadata includes `market_version`, `token_id`, `condition_id`, `market_id`, and `event_id`
when known. `market_version` records the accepted market protocol, `v1` or `v2`. `token_id` contains the
selected CTF token ID or V2 position ID used for books, historical trades, and subscriptions.

These strings contain the received JSON objects before enrichment. Tick-size updates preserve them. Use the
instrument's typed price increment for the current tick size. The adapter does not fetch additional related
resources solely to populate metadata. Storing the original JSON strings preserves unknown fields and numeric
precision across serialization formats. Decode them when needed:

```python
import json
from decimal import Decimal

market = json.loads(instrument.info["gamma_market"], parse_float=Decimal)
```

### Historical metadata

The historical `PolymarketDataLoader` retains these JSON strings under `resolution_metadata["gamma_market"]`
instead of `instrument.info`. For event loading, it also retains `resolution_metadata["gamma_event"]`. Fetched
responses can contain terminal outcomes unknown during the historical period, so the loader keeps them in
resolution metadata. Decode these strings with `json.loads` as above. The instrument uses the selected
Gamma outcome ID and label; CLOB metadata must match that pair.

## Numeric precision

Financial wire values are decoded directly as decimals. Values outside the supported decimal or
domain-type range fail HTTP decoding or report construction. WebSocket and PolyBolt handlers log and
skip invalid updates. Report construction does not substitute zero for an invalid price or quantity.

For an aggregated taker fill, the reported price multiplied by the fill quantity must preserve
the sum of execution notionals after rounding both amounts to six decimal places. The adapter
checks neighboring representable average prices when rounding the average would change that
settlement amount. Equal-price executions also undergo this check before the adapter accepts a
price snapped to instrument precision.

Standard-precision builds support up to nine decimal places for prices; high-precision builds
support up to sixteen. In standard precision, some executions cannot be represented by one
average price that preserves settlement cash, especially for large quantities. The adapter
rejects those fills with `taker matched average cannot preserve the settlement notional` rather
than reporting an inaccurate amount. The same check applies in high precision.

This is a local fill-admission error, not a venue order rejection or cancellation: the trade may
already have executed. The adapter logs invalid WebSocket evidence, does not apply it as a fill,
and quarantines the trade for REST resolution. REST fill report construction returns an error.
Do not interpret the absence of an applied fill as proof that the order did not trade.

## Fees

The instrument provider and historical data loader use Gamma's `feeSchedule.rate` as the taker rate.
During provider or historical loading, a fee-enabled market with a missing or zero rate uses zero.
The adapter logs a warning unless `feeType` is `zero_fees`.
Runtime automatic instrument loading also uses zero for a missing or zero rate, but does not log this warning.
The CLOB `/fee-rate` response's `base_fee` is a legacy base fee and does not supply the effective taker rate.
A zero estimate can therefore mean the effective rate was unavailable.

The adapter reads each instrument's `fee_schedule` and applies its `rate` and `exponent` as:

```text
platform fee = shares * rate * (price * (1 - price)) ^ exponent
```

The public schedule uses exponent `1`, which is Polymarket's published
`C * feeRate * p * (1 - p)` formula. Platform fees peak at `p = 0.50`, decrease
symmetrically toward the extremes, and apply only to taker fills.

Since November 20, 2026 at 23:59 UTC, Polymarket DeFi uses revised taker fee coefficients,
revised taker rebate tiers, and account-level maker tiers that replace daily market-wide pools.
The taker fee formula stays the same.
See the [November fee and rebate changes](https://docs.polymarket.com/changelog/predictions#defi-fee-and-rebate-changes).

Quote-quantity market buys and newly admitted taker fills can use the prior coefficient while
the adapter holds stale instrument metadata. See [Periodic instrument refresh](#periodic-instrument-refresh)
for refresh coverage and [Fee basis across instrument updates](#fee-basis-across-instrument-updates)
for retained fills.

The table shows the published schedule before the cutover.

| Category        | Taker `feeRate` | Maker `feeRate` | Maker rebate |
| --------------- | --------------- | --------------- | ------------ |
| Crypto          | 0.07            | 0               | 20%          |
| Sports          | 0.05            | 0               | 15%          |
| Finance         | 0.04            | 0               | 25%          |
| Politics        | 0.04            | 0               | 25%          |
| Economics       | 0.05            | 0               | 25%          |
| Culture         | 0.05            | 0               | 25%          |
| Weather         | 0.05            | 0               | 25%          |
| Other / General | 0.05            | 0               | 25%          |
| Mentions        | 0.04            | 0               | 25%          |
| Tech            | 0.04            | 0               | 25%          |
| Geopolitics     | 0               | 0               | -            |

### Builder code attribution

Every order signed by the adapter carries the hard-coded Nautilus builder code. Its builder fee
rate is fixed at zero and is not configurable.

### Fill commission handling

Instrument `fee_schedule` metadata stores decimal parameters as strings. Readers also accept legacy numeric
metadata.

For the latest public schedule, see Polymarket's
[Fees](https://docs.polymarket.com/trading/fees) documentation.

The live fee curve uses exact decimal arithmetic, so the exponent must be a whole number. Negative
rates, fractional or negative exponents, and arithmetic overflow return errors.

`FillReport.commission` is denominated in pUSD. For a taker trade with maker execution evidence,
the adapter evaluates the fee curve for each execution's matched quantity and effective taker
price, sums the unrounded fees, then floors the total to five decimal places once per trade.
It does not evaluate the nonlinear fee curve at the average fill price or floor each execution
fee separately. Without maker execution evidence, it uses the top-level wire size and price.
Neither path uses a price snapped to instrument precision for the fee calculation.

Commission is an estimate from the instrument's fee metadata, not a venue-reported charge.
The venue adds BUY taker fees to the pUSD spend and deducts SELL taker fees from the pUSD proceeds,
so the position quantity equals the shares filled. Maker commission remains zero.

If the exact result cannot be represented as `Money`, the adapter returns an error instead of using
zero or a generic commission. See the
[commission failure contract](../developer_guide/adapters.md#commission-failure-handling).

#### Fee basis across instrument updates

A taker fill first received on the user WebSocket or from a targeted REST read retains its fee rate and
exponent for the execution client's lifetime. A client reset clears those records. A trade first received
after a schedule refresh uses the refreshed schedule.

Later confirmation and fill reports for a retained trade recompute commission from that basis and
the incoming execution evidence, using individual maker matches when present. They do not use
fee schedules loaded after admission.

When venue evidence is otherwise unchanged, the applied fill keeps its original quantity, price,
and commission. The trade is neither quarantined nor hard-faulted.

The retained basis is local instrument metadata, not a venue-reported fee. It does not prove the
venue charged that amount. A schedule that was missing or wrong at first admission stays on that
fill.

:::warning
Fills applied from reconciliation reports, and fills rebuilt from the cache, have no retained
basis. A later fee-schedule change can still conflict with their applied commission. The adapter
does not store the basis in the cache.
:::

#### Commission errors

A commission construction error fails a direct fill report request, terminal trade-history recovery,
or complete mass status. Startup returns a mass-status error without applying that client's reports.

When an active order's trade-history request fails, the adapter logs the error and caps matched
quantity to fills already applied in core. Reconciliation then defers any unsupported residual
quantity. Commission construction and settlement validation errors instead fail the report request.

The adapter does not drop a failed fill while returning an order or position report that could
recreate its quantity without the Polymarket commission.

### Backtest fee model

Use `PolymarketFeeModel` to estimate taker fees before rebates. When parsing live or saved Gamma
responses, the adapter keeps the taker fee parameters and retains the market-level `rebateRate` in
the raw response. It sets the instrument's effective `rebateRate` to zero, so the model returns zero
maker commission.

Live maker fills have zero commission. Polymarket pays maker rebates separately, based on the
account's tier or an applicable campaign. Fee-free trades and combos are ineligible for maker rebates.
Maker and taker rebate tiers use separate 30-day weighted volumes. Model account-level rebates
separately. See the [Maker Rebates Program](https://docs.polymarket.com/programs/maker-rebates).

The model reads `rate`, `rebateRate`, `exponent`, and `takerOnly` from each binary option instrument's
`fee_schedule`. It requires a maker or taker liquidity side, a fill price in `[0, 1]`, and a taker-only
schedule with exponent `1`. Unsupported instruments and invalid inputs return an error. An instrument
without a fee schedule produces zero commission.

`PolymarketDataLoader` reads the current taker schedule at instrument load time. The date range passed
to `load_trades` filters trades. The fee model uses the attached instrument schedule for every fill. Use the effective
schedule for each simulated period, and split replays that span the November 20, 2026 fee cutover.
For current-period replays, reload any instrument that still carries a legacy pool share.

```rust tab="Rust"
use nautilus_execution::models::fee::FeeModelHandle;
use nautilus_polymarket::models::PolymarketFeeModel;

let fee_model = FeeModelHandle::new(PolymarketFeeModel);
```

```python tab="Python"
from nautilus_trader.adapters.polymarket import PolymarketFeeModel

fee_model = PolymarketFeeModel()
```

Pass the Rust handle through
`nautilus_backtest::config::SimulatedVenueConfig::builder().fee_model(...)`. In Python, pass the model
to `BacktestEngine.add_venue` as `fee_model` or set it on `BacktestVenueConfig.fee_model`.

#### Historical maker pool estimates

For replays before the cutover, attach the effective pool schedule for that period or use an archived
instrument that carries it. For maker fills, the model credits `fee_equivalent * rebateRate` as negative
commission. The fee equivalent uses the platform fee formula with the historical taker `rate`. The table
in [Fees](#fees) lists the historical category shares.

The estimate applies the pool share to each fill. Other makers' fee equivalents, daily aggregation,
the minimum payout threshold, and separate pUSD payments are outside the model.

## Reconciliation

The Polymarket API returns either all active (open) orders or specific orders when queried by
the Polymarket order ID (`venue_order_id`). The execution reconciliation procedure for Polymarket
is as follows:

- Generate order reports for all instruments with active (open) orders, as reported by Polymarket.
- Generate filled order reports from confirmed trades for orders that closed before startup and are not in the
  cache, so their fills apply with the venue quantity and commission. For an instrument with a position
  report, the fills must explain that position. See [report precision](#report-precision). Without a lookback
  window, only those instruments qualify, because fills miss balance changes such as redemption. See
  [missing reports](#missing-reports).
- In owner mode, generate position reports from current user positions reported by Polymarket's Data API.
  Session mode omits these wallet-wide positions. See [session keys](#session-keys).
- Compare these reports with Nautilus execution state.
- Generate missing orders to bring Nautilus execution state in line with positions reported by
  Polymarket.

### Position reports

#### Report precision

The Data API reports position size and average price to four decimal places. A position report
instead uses the quantity and average entry price from confirmed mass-status fills when:

- The fills build one long position from zero without returning to flat.
- Their quantity differs from the reported size by less than `0.0001`.
- No buy and sell have overlapping match times, which would make their order ambiguous. A
  whole-second match time overlaps every match in that second.

Startup applies qualifying fills without a synthetic rounding adjustment.

Otherwise, including when the cache retains an open position that other trades built, the report
keeps the Data API values, and the fills of closed orders in that instrument are not reported.
These reports set `avg_px_open_precision` to 4, so a retained position whose fills fell outside a
bounded lookback still passes the startup entry-price check against the truncated average. See [reported entry averages](../concepts/execution/reconciliation.md#reported-entry-averages).

#### Resolved balances

Position reports omit resolved balances:

- A balance in an instrument that Nautilus settled from an `InstrumentClose` is always omitted, so
  reconciliation cannot reopen settled exposure.
- A balance that the Data API marks `redeemable` is omitted when the account has no open Nautilus
  position in that instrument. While an open position still holds it, the balance stays reported
  until settlement closes the position.

The adapter drops these balances before instrument mapping, so an expired instrument that is no
longer loaded does not fail reconciliation. The outcome tokens stay in the wallet until redeemed.

#### Missing reports

A missing position report is not evidence of a flat position. Redemption removes a balance from the Data API
without a trade, and Polymarket can redeem winning tokens automatically shortly after resolution. Continuous
position checks therefore never close a position that the Data API no longer reports. Open positions close
through fills or settlement.

### Settlement precedence

Fill, position status, and mass-status reports fail instead of returning coverage
that reconciliation could use to infer fills while:

- A trade is quarantined, hard-faulted, awaiting a REST read after a reconnect, or waiting for the
  engine to apply a fill or void.
- The adapter reads a submitted order with an unknown outcome, or the trades of an order that was
  live during a WebSocket disconnect.
- The adapter rebuilds its settlement records on connect.

Order status reports fail for those conditions, except while a fill or void is only waiting for
the engine to apply it. The report still includes the account's open orders. That order's reported
filled quantity stays at the cached quantity until the engine applies the fill or void, even when
another confirmed trade would otherwise raise it.

Mass status checks the whole account. The other reports check the requested instrument or order. If a trade
quarantined for message validation failure has no earlier admitted legs, it blocks every report. Otherwise the
order and instrument scope of those legs applies. See [settlement updates](#settlement-updates) for how trades
resolve.

`QueryOrder` checks settlement before and after its venue reads. Waiting for the engine to apply
a fill or void still leaves this query unresolved. If settlement evidence for the order remains
unresolved, the query emits no status report and leaves the local order unchanged.
Queries for an unacknowledged submission still use
[unknown-outcome reconciliation](#unknown-outcome-reconciliation).

Fill-report generation checks retained settlement outcomes and rejects a `CONFIRMED` trade row that:

- Belongs to a trade already settled as `FAILED`.
- Contradicts a retained terminal leg.
- Adds a leg to a retained terminal trade.

Rejection fails the report request without creating a fill or changing the retained outcome. Scoped report
evidence cannot establish a terminal outcome for the complete trade. Only the
[targeted terminal REST read](#failed-trades-and-rest-resolution) can do that. Applied fill values take
precedence over non-terminal REST copies.

Order reports cap `filled_qty` using fills already applied in core and fill reports that pass
settlement validation, counting each fill once. This cap applies with or without a lookback window.

### Missing orders and API lag

#### Open-order checks

Periodic open-order checks are disabled by default (`open_check_interval_secs=None`). Configure
these checks on the node's `LiveExecutionEngineConfig`, separately from the Polymarket client.
Startup reconciliation and WebSocket processing do not depend on enabling this timer.

With the default `open_check_open_only=True`, eligible misses from successful bulk reports advance the
missing-order retry counter. Orders still owned by in-flight recovery are skipped. After timeout restores
an order's prior status, a targeted query can recover a venue-side cancellation missed by the WebSocket.
An open-only response can omit an order that has just filled or been canceled.

Both open-only and full-history checks use the recent local activity window, complete responsible-client
coverage, configured lookback, and `open_check_missing_retries` before issuing a targeted query. A positive
bulk report resets the counter. Sending an open-only missing-order query also resets the counter, so another
attempt needs a fresh set of eligible checks. Query limits and throttling apply.
`open_check_threshold_ms=5000` is a settling window since local activity, not a minimum order age.
With `open_check_missing_retries=5`, the fifth eligible miss schedules one targeted query.

A returned report reconciles with its fills. If targeted coverage returns no report, open-only mode keeps the
order open. Full-history mode (`open_check_open_only=False`) retains unacknowledged Polymarket submissions,
resolves `ACCEPTED` as `REJECTED` and `PARTIALLY_FILLED` as `CANCELED`, and leaves pending update or cancel
states unresolved. Failed or incomplete targeted coverage defers resolution in both modes.

Polymarket first attempts [single-order recovery from trades](#single-order-recovery-from-trades) when its
order lookup is empty. For a previously accepted cached order, empty trade history produces a `CANCELED`
report with `ORDER_NOT_FOUND_AT_VENUE`. An order that was never accepted remains unresolved. Pending trades
instead preserve a non-terminal state.

:::warning
A successful empty order lookup plus empty trade history cannot distinguish venue cancellation from replica
lag. In either check mode, the fallback can close a previously accepted local order during sustained lag.
The settling window and retry count reduce this risk. They do not prove that an order no longer exists.
:::

#### Position checks

Position checks have their own `position_check_interval_secs`, also disabled by default. Open-order checks do
not poll wallet positions. Owner-mode position reports come from the Data API and can reflect a different
point in time from CLOB orders and trades. Session mode omits wallet-wide position reports.

Treat an apparent position mismatch as requiring reconciliation, not as proof that a particular fill is false.
A position the Data API no longer reports stays open until a fill or settlement closes it. See
[missing reports](#missing-reports).

### Mass-status reconciliation

Mass-status reconciliation pairs each order report with its venue fill reports to preserve trade IDs
and commissions. Polymarket requires authoritative fills for all order status reconciliation. If the
reported total exceeds the available fills, reconciliation waits for the missing trades before applying
the dependent status transition. Position-only corrections are unchanged.

Mass status caps REST matched quantity using fills already applied in core and authenticated
`CONFIRMED` fill reports that pass settlement validation, counting each fill once. This prevents
pending settlement from creating an inferred fill, with or without a lookback window. Applied fills
outside the lookback window still contribute to the cap.

#### Trade history scope

The scope of a trade history request sets which wallets it covers:

- **One trade or instrument**: Covers every wallet that shares the API key. A request for one order uses
  the order's instrument when it is known.
- **All instruments**, as in a mass status: Covers only the configured `funder` wallet, or the signing
  address when `funder` is unset. It leaves out trades from other wallets that share the API key.

Open orders cover every wallet on the API key, so reconciliation treats another wallet's orders as follows:

- **Mass status**: Also requests trades for the markets of that wallet's partly filled open orders, over the
  same window, so those orders keep their fills.
- **Periodic open-order checks**: Do not detect a missed fill while that wallet's order stays open.

That wallet's other trades and its positions stay out of the mass status. A trade that fills both an open
and a closed order of that wallet includes both fills.

#### Window bounds and match times

- **Bounds**: Fill report time ranges include both bounds. Mass status with a lookback keeps trades
  matched from the lookback start up to the time the mass status starts.
- **Match times**: REST fills use the CLOB `match_time_micro` field when it falls in the `match_time`
  second, and `match_time` otherwise. A whole-second match time stands for that entire second, so the
  adapter's fill reports for a window that starts later in that second still include it. The live
  node's periodic position check compares report times exactly and drops such a fill.
- **Applied fills**: A fill applied from a whole-second observation, such as a user WebSocket fill,
  keeps that time when REST later reports the trade in microseconds within the same second. A REST
  time outside that second contradicts the applied fill. See [settlement faults](#settlement-faults).
- **Repeated reads**: The adapter expects every REST read of a trade to carry the same
  `match_time_micro`. A read that adds, drops, or changes it contradicts the earlier REST evidence:
  a later terminal REST result faults the trade, and a fill report or mass status that receives both
  copies fails.

#### Restarting after order modification

Persist order and position history to retain `ClientOrderId`, logical quantity, and venue ID history.
[Venue responses](https://docs.polymarket.com/trading/manage-orders) have no client order ID or
predecessor link, so an empty-cache restart loses chain identity. With default reconciliation:

- **Live successor**: Reconciliation adopts an external order with its venue ID as `ClientOrderId`
  and its signed leg quantity. Queries and cancels target that venue ID.
- **Predecessor fills**: These recover as separate market orders with real trade IDs and reconstructed
  commissions when history matches wallet exposure or a bounded window has no position report.
  `Filled` covers recovered fills only; original size, limit price, time in force, and cancellation
  status stay unknown.
- **History limits**: A complete window can omit older predecessor fills because recovery follows each
  live order's own venue order ID. Synthetic fills can restore exposure, but holdings cannot recover
  missing trade IDs, order terms, or historical commissions.

#### Recovering fills outside the lookback

1. When an order includes `associate_trades`, the adapter validates those references even if the
   order reports zero matched shares. It reuses trades in the window, skips references already
   applied to the cached venue order, and fetches missing references by trade ID without a time filter.
1. If an open order was created at or before the lookback boundary and its matched quantity remains
   unaccounted for, the adapter queries older authenticated trades for its market. The query spans
   the earliest such order's creation time and the lookback boundary. The adapter matches maker and
   taker legs by venue order ID and validates ownership, instrument, side, and settlement.

Repeated observations contribute one fill per order leg and trade ID. Applied fills returned within
the window still pass through position reconciliation.

Both recovery steps issue requests in sequence. If they exceed the node's
`timeout_reconciliation` (30 seconds by default), startup fails. Increase the timeout when
restoring orders with extensive older history.

Mass status fails on missing unapplied references, failed trade ID lookups, or contradictory
evidence. It also fails if confirmed and cached fills exceed an open order's matched quantity.
If an older market query fails or the fill history remains short, mass status preserves the active
orders and recovered fills and marks the window [incomplete](#completeness-checks).

Recovery restores a resting BUY or SELL order's older partial fill with the same [trade ID as live
fills](#trade-id-derivation), execution price, and reconstructed commission before later completion
adds the remaining quantity. Wallet holdings do not establish which order filled.

Session mode uses the same recovery but omits wallet-wide positions. On an empty cache, startup
restores historical order fills without opening a session position.

Recovered taker fills use the loaded instrument fee schedule unless the execution client retains
a basis from first admission on the user WebSocket or a targeted REST read. The loaded schedule
does not prove that fees are unchanged since an older execution. Maker commission remains zero.
See [Fill commission handling](#fill-commission-handling).

#### Position alignment and cache history

Position alignment first uses the combined window and recovered fills. If those fills do not align
with a wallet position, the adapter tries the original window fills for that position. This preserves
closed order reports, real trade IDs, and commissions supported by the bounded window. If incomplete
position history requires a synthetic opening fill, realized PnL for reconstructed closed lifecycles
is an estimate.

For instruments without a retained open position, bounded mass status checks that default position
reconciliation preserves every unapplied open-order fill, including fills within the window. It
fails if the adjustment discards history, for example when other orders close one position and open another.

Before retrying such a restart, restore a consistent cache containing the real order fills and
their position history. Clearing the cache alone does not resolve discarded history. This check
assumes default position reconciliation even if the node filters position reports or excludes the
instrument from position reconciliation.

:::warning
This recovery does not migrate cached inferred fills into venue fills. Before reusing orders and
positions containing such fills, start with a clean cache or migrate them with a custom script that
preserves their history. The cache's in-session purge methods skip open orders and positions.
[Cache database configuration](../concepts/cache.md#database-configuration) describes restart settings:
`CacheConfig.flush_on_start = true` clears all of the trader's cached state, including data for other adapters.
:::

#### Completeness checks

A bounded mass status is complete only when:

- Every required older market query succeeds.
- Every in-scope historical fill maps to an instrument.
- Every in-window confirmed maker trade has an owned maker order.
- Every in-scope confirmed trade has an event time.
- Every fill is backed by an order report or an eligible cached order.
- Confirmed and cached fills account for every open order's matched quantity.

An eligible cached order must match the fill's account and instrument and carry its venue order ID.
An earlier ID from an [order modification](#order-modification) counts only if the fill is already
on that order. When `instrument_config.load_ids` is non-empty, the instrument must also be listed.
Cached orders do not offset unmapped, unowned maker, or untimestamped trades.

Unsupported-market open orders and holdings are skipped, but confirmed trades still participate in
these completeness checks. With no `load_ids` scope, an unmapped trade on an unsupported market makes
the bounded window incomplete. Confirmed trades mapped to cached instruments without explicit `v1` or `v2`
metadata fail report construction before these completeness checks.

For an incomplete window, the adapter logs a warning listing each failing condition before the
engine logs its incomplete-report warning. It emits no additional report for a cached closed order, so
reconciliation does not apply that order's quantity or commission again.

#### Runtime checks and report failures

Runtime order checks fetch confirmed trade history when the venue's matched quantity exceeds the
local order's applied fill quantity. Unpaired fill reports retain the normal fill-only path.

If an initial trade history request for a mass status fails, startup stops with the error before applying
that mass status. The adapter never treats the failure as an empty history. On an HTTP 5xx error, set
`reconciliation_lookback_mins` on the node's `LiveExecutionEngineConfig`, or reduce it if already set, to
request less history. The setting applies to every execution client on the node, and a bounded window has
its own [completeness checks](#completeness-checks).

A commission construction error fails the complete REST report request. Startup returns the error without
applying a mass status. Periodic and targeted reconciliation defer the affected work. The adapter does not
drop the failed fill because an order or position report could then recreate its quantity without the
Polymarket commission.

### Single-order recovery from trades

`/data/order/{id}` can return live or terminal orders. When it returns no order for a known ID,
`generate_order_status_report` falls back to `/data/trades` for the order's market and filters the returned
trades by the venue order ID. This recovers a cached order whose terminal WebSocket update was missed. In
full-history mode, it prevents the engine from resolving a local `ACCEPTED` order as `REJECTED`. That false
rejection would discard fills that already happened at the venue.

Only `CONFIRMED` trades contribute to recovered fills. Pending and failed settlement states do
not. A fill or void still waiting for the engine does not contribute, even when REST reports that
trade as `CONFIRMED`.

The cached order is resolved via `client_order_id`, falling back to the cache's `venue_order_id` index when
only the venue ID is known. When the request supplies or resolves to a `client_order_id`, the cached order
must be a base-denominated `LIMIT` order. Otherwise the request returns an error. An unassociated venue-order
request without a cached order defers to the engine rather than synthesizing an external order from trade
history alone:

- Cached order + recovered fills covering the cached quantity: returns `Filled`. Non-IOC orders
  also return `Filled` when the positive remainder is less than 0.01 shares.
- Cached IOC/FAK order + any positive remainder, or another order with a remainder of at least
  0.01 shares:
  returns `Canceled` with the recovered `filled_qty`. Targeted reconciliation applies the associated
  fill reports before closing the remainder. If terminal quantity is still unaccounted for, the
  engine defers the terminal transition rather than discarding the missing fills.
- Previously accepted cached order, no trades, and no fill or void waiting for the engine:
  returns `Canceled` with `cancel_reason="ORDER_NOT_FOUND_AT_VENUE"`.
- Cached order with a fill or void still waiting for the engine: returns the cached status and
  filled quantity, including when REST omits that trade or the fill is on a previous venue order
  id. It is not `Canceled`.
- Cached order that was never accepted, no trades: returns `None`, preserving its unresolved state.
- Cached order with any `MATCHED`, `MINED`, or `RETRYING` trade: a singular order query preserves
  the locally applied matched quantity while terminal REST recovery waits for `CONFIRMED` or
  `FAILED`.
- No cached order and no known client association (regardless of trades): returns `None`. The engine's
  not-found-at-venue path resolves the local entry only in full-history mode.

The bulk open-order response does not itself perform this per-order recovery. In either mode, the engine
requests it after the missing-order retry threshold for eligible orders. Open-only checks skip orders still
owned by in-flight recovery. The adapter's absence-based `Canceled` fallback applies in both modes, even
though the engine itself keeps a no-report result open in open-only mode. See
[missing orders and API lag](#missing-orders-and-api-lag).

### Ghost fills and cumulative quantities

Duplicate delivery, failed settlement, and delayed REST snapshots require different handling.

#### Duplicate fills

The adapter tracks each venue trade ID and emits each fill at most once. REST and WebSocket use
the same [fill identifiers](#trade-id-derivation), so replaying a fill does not add its quantity again.
See [fill recovery and deduplication](#fill-recovery-and-deduplication).

#### Failed settlement

For orders submitted in the current WebSocket session, `MATCHED` emits a fill before final settlement. `MINED`
and `RETRYING` do not emit another fill. `CONFIRMED` can recover a fill whose earlier update was missed. A
WebSocket `FAILED` quarantines the trade. Only a targeted REST `FAILED` result voids locally applied fills and
suppresses buffered fills for that trade.

Exposure can therefore change before finality: for current-session orders the adapter does not wait
for confirmation. After a reconnect or restart, fills on existing orders wait for a terminal REST
result. See [settlement updates](#settlement-updates).

#### Cumulative reports

`filled_qty` is an order total. Reconciliation applies unseen fills. For example, with 5 shares
already applied and a reported total of 7, the remaining 2 need matching executions.

A lower continuous order report does not by itself reverse applied fills. Fill void events and startup
snapshot reconciliation provide correction paths, so the local total is not an irreversible floor.

#### REST evidence and cache state

For runtime order checks, the adapter caps REST matched quantity at
`min(venue_matched, max(local_applied, settlement_validated_quantity))`.

The validated quantity combines effective fills in cached order history with fill reports that pass
settlement validation:

- Each venue fill ID counts once across applied fills and report rows.
- Inferred core fills provide a floor rather than additional venue evidence. A later venue report
  for the same quantity cannot inflate the total.
- Cumulative fill voids remove only the corrected quantity. An older report cannot restore that
  quantity through the cap.

If core still retains quantity for a leg whose targeted REST settlement is `FAILED`, report generation
fails closed rather than preserving that failed exposure through the cap.

WebSocket fills awaiting core processing do not raise the local applied-fill floor. This prevents an
unsupported increase in REST `size_matched` from becoming an inferred fill while preserving applied fills.
Mass status uses the same validated quantity with or without a lookback window. See
[mass-status reconciliation](#mass-status-reconciliation).

The cache retains order identity, applied fills, and correction history used for replay handling. It is
not an unconditional override of venue state, and missing or lagging venue evidence cannot establish
settlement finality.

## Fill quantity normalization

Polymarket wire amounts use six-decimal fixed-point mantissas. Market SELL signing truncates the
share-denominated `makerAmount` to two decimal places, while market BUY quote conversion can leave a few
microshares of drift between the registered and filled quantities. Every fill keeps the venue quantity.
Truncation is fixed in absolute share terms, so for underfill the adapter uses
`DUST_SNAP_THRESHOLD_DEC = 0.01` shares. A shortfall at or above that threshold remains a real partial fill.

| Direction | Source                                         | Adapter behavior                                      |
| --------- | ---------------------------------------------- | ----------------------------------------------------- |
| Overfill  | BUY filled below its limit, or quote drift     | Raise the BUY order quantity to the fill              |
| Underfill | Signed or venue quantity truncation (`< 0.01`) | Lower order quantity to the fill on terminal evidence |

A hard-faulted trade that touches the order withholds that normalization and the FAK remainder
cancellation inferred from settlement confirmation or a REST underfill.
See [Settlement faults](#settlement-faults).

See [BUY overfills](#buy-overfills) for how a BUY can receive more shares than it signed.

### BUY overfills

The CLOB's [order workflows](https://docs.polymarket.com/trading/place-orders) take a nominal share
target for GTC and GTD limit BUYs and a pUSD amount for FOK and FAK BUYs. These request units do not
impose an on-chain share cap: ExchangeV3 tracks actual collateral spent. A BUY can receive more
shares than it signed.

A limit BUY is converted to signed shares before posting. A market BUY is posted in pUSD and updated
to signed shares when the submit succeeds or its outcome is unknown. The adapter keeps the venue
fill quantity and raises the order to match. A SELL is sized in shares, and the venue does not credit
more than signed.

:::info
A BUY order's quantity can increase after submission, through an `OrderUpdated` event. Treat its
filled quantity, or the position quantity, as the shares held.
:::

#### Why a BUY receives extra shares

The signed order sets `makerAmount` (pUSD to spend) and `takerAmount` (shares to receive). The
exchange guarantees at least that ratio of shares per pUSD for whatever part executes, then credits
the shares actually delivered. A partial execution spends less and receives proportionally fewer
shares. A full execution receives more than `takerAmount` in two cases:

- Price improvement: a FOK or FAK limit BUY of 9 shares at 0.58 commits 5.22 pUSD. Filled entirely at 0.56, it
  receives 9.321429 shares.
- Signing precision: a market BUY signs shares truncated to the tick's decimal places plus two,
  while settlement uses six. A 5 pUSD market BUY at 0.66 signs 7.5757 shares and receives 7.575758.

#### How the adapter raises the order quantity

The execution engine rejects a fill past the order quantity by default, so the quantity rises
first through an `OrderUpdated` event:

| Path                                                         | Raises when                                                                              | Quantity                                                                |
| ------------------------------------------------------------ | ---------------------------------------------------------------------------------------- | ----------------------------------------------------------------------- |
| WebSocket fill                                               | The adapter holds the order, including a trade found after a user-stream gap             | Cumulative filled quantity                                              |
| REST report with fills, or an execution-engine status report | The filled quantity exceeds the local order, including during a pending cancel or modify | Evidence-capped filled quantity, plus quantity voided without reopening |
| Standalone fill report                                       | The order is not already filled                                                          | Filled quantity plus that fill                                          |

For a targeted check, the live manager requests the missing fills even when the recovered status
is `Filled`. A terminal quantity correction takes effect at recovery time, so a local signing
update later than the venue match cannot mask it. The fill keeps its original match time.

At startup, the CLOB can omit an order that the cache still shows as open. When confirmed fills
on its current venue order ID exceed the available shares of a base-sized BUY, the adapter pairs
those fills with a terminal order report. The manager raises the quantity before applying the
fills and checks which trades the position already covers. Both paths retain venue trade IDs
and commissions. Replaying a trade leaves the position and fees unchanged.

A standalone fill keeps its trade ID and commission, and a replay does not apply it again. It
covers a position-check fill and a fill reported with no captured order context. A status report
for a modified order also includes quantity voided without reopening on earlier venue orders. A
standalone report does not.

Commission uses the venue fill quantity. Leave `LiveExecutionEngineConfig.allow_overfills`
disabled. Enabling it skips the standalone raise and applies that fill past the order quantity.

#### Recovery limitations

The engine rejects:

- A SELL fill past the signed quantity.
- A BUY that is quote-sized locally.
- A fill whose venue order ID is not one of the order's.
- A later fill on an already filled order.

Two other cases leave the order quantity unchanged:

- A position-check fill for an earlier venue order ID of a modified order. The manager holds it
  back because it does not match the order's current venue order ID.
- A pending `Filled` report whose filled quantity does not exceed the local order. The fills apply
  against the unchanged quantity.

An unmatched fill in a runtime mass-status report sent to the execution engine uses the standalone
raise.

If the position check cannot apply a fill, it holds position reconciliation until
`position_check_threshold_ms` passes. A later check then synthesizes a correcting fill, without the
venue commission, when `generate_missing_orders` is enabled.

### Terminal order handling

[Terminal quantity normalization](#terminal-quantity-normalization) starts from a `MATCHED` order
update for resting orders, a NEX taker `PLACEMENT` with status `MATCHED`, or a confirming legacy
FOK trade. The reconciliation `OrderUpdated` lowers the order quantity to the cumulative venue
fill. Positions, balances, and commissions stay unchanged.

IOC maps to venue FAK. The source of the cancellation depends on the evidence.

- **NEX user feed**. A `CANCELLATION` with status `MATCHED` closes the unfilled remainder. Later
  fills still apply without a second cancellation for a tracked order. A NEX trade confirmation
  alone cannot close the order because another trade for that order can still arrive.
- **Legacy user feed**. A confirmed taker trade can close a FAK remainder. See
  [trade ID derivation](#trade-id-derivation) for the distinction between NEX and legacy trade IDs.
- **REST**. The adapter infers `Canceled` for a `MATCHED` FAK with `size_matched < original_size`.
  Both fields are in shares.

When a confirmed trade arrives before the submit response, the same handling runs after buffered
fills drain. A buffered `Canceled`, `Expired`, or `Rejected` report takes precedence.

A hard-faulted trade that touches the order withholds terminal quantity normalization and
cancellation inferred from confirmation or a REST underfill. An explicit venue cancellation still
applies. See [Settlement faults](#settlement-faults).

### Commissions and tracking scope

`FillReport.commission` is computed from the venue-reported fill size, the same quantity the fill
carries.

The fill tracker is keyed by `venue_order_id`. It registers orders on accept and restores cached open orders
on startup, so the WebSocket overfill raise applies only to orders it tracks. `DUST_SNAP_THRESHOLD_DEC` is not
configurable per-strategy. It lives in `nautilus_polymarket::common::consts`.

### Order message size denomination

The unit of `original_size` on a user-channel `order` message depends on the order:

- **Market order type (`FAK` or `FOK`) BUY**: The signed `makerAmount`, which is the pUSD budget
  rather than a share count, so a BUY of 100 shares at 0.01 reports `1`. The adapter divides by the
  order price when it must express that venue amount as shares in an order status report.
- **Resting type (`GTC` or `GTD`) BUY**: Shares, so a BUY of 5 shares at 0.10 reports `5`. The size
  passes through unchanged: converting a share-denominated size would misreport every
  externally-managed resting order.
- **SELL**: Shares. A SELL signs shares as its maker amount and needs no conversion.

NEX publishes an `order` message for every accepted order, including `FAK` and `FOK` orders
that never rest. If a delayed NEX FOK cannot fill when released, the order message is
`CANCELLATION` with status `CANCELED`. Legacy fills can arrive through `trade` messages alone.

Locally submitted quote-sized limit BUYs use the share quantity derived during signing as their
authoritative fill-tracker quantity.

### Exec tester close residuals

`close_positions_qty_precision` is an `ExecTesterConfig` option. It defaults to `None`, which submits the full
position quantity. The Rust and Python Polymarket examples set it to `2` because
[market order maker amounts allow two decimals](#precision-limits). The examples also set
`close_positions_time_in_force=IOC`. Custom configurations must use `IOC` or `FOK` because Polymarket rejects
`GTC` market orders.

On stop, the tester truncates only the submitted market SELL quantity to the configured decimal
precision and logs the exact difference at WARN level. It does not round the position state or
create a synthetic fill.

A 5 pUSD BUY that fills 5.1975 shares therefore submits a 5.19-share close. After the venue fills
that order, the position remains open at exactly 0.0075 shares.

- If the whole position is below 0.01 shares, the tester warns and submits no zero-quantity order.
- A non-zero close must satisfy the venue's order constraints. Rejection leaves the full position open.

Treat close-on-stop as best-effort. Check the position and warning before assuming the account is
flat. See the [position reporting limitation](#limitations-and-considerations) for sub-0.01-share venue reports.
Before stopping after a BUY, follow the [settlement readiness warning](#settlement-updates).

## WebSockets

`PolymarketWebSocketClient` uses the Nautilus Rust `WebSocketClient`.

### Data

The data adapter opens `market` subscriptions dynamically as instruments are requested. It spreads
those subscriptions across a pool of market WebSocket connections so that no single connection
carries more than `ws_max_subscriptions` assets. The pool grows lazily (a universe below the cap
stays on one connection) and closes a secondary connection once it owns no assets.

The pool does not open a connection when the data client connects, unless `subscribe_new_markets`
is set. That setting opens the primary connection for new-market discovery. Otherwise the first
asset subscription opens a connection.

Each connection replays only its own assets on reconnect. A shard reconnect clears its local books and
gates book deltas and book-derived `best_bid_ask` tops until fresh snapshots arrive.

Fresh book subscriptions and reconnects arm a one-shot `book_snapshot_timeout_secs` monitor. If the initial
snapshot is lost, this deadline starts recovery even without venue updates. While armed, early updates and rejected
snapshots leave the book gated until a valid snapshot arrives or recovery starts.

A zero timeout disables initial and reconnect deadlines, plus per-attempt snapshot deadlines
within the 180-second retry budget. The budget still ends a pending attempt; later attempts time out after one minute.

On first subscribe, the venue sends a `book` snapshot if the book is available. The venue ignores
duplicate subscribes. A book-delta subscription can join an asset held by quotes, trades, or
resolution watches. Without an accepted snapshot, it starts recovery unless an armed deadline or
running recovery already covers the book. Recovery cycles the asset's subscription until a valid
snapshot arrives.

A single `price_change` payload can contain interleaved updates for several assets. The adapter
groups book updates by asset. A [sequenced group](#market-feed-sequencing) emits at most one delta
batch. On the legacy feed, the adapter emits one [normalized delta batch](#price-change-bursts) per
consecutive hash group. Quote processing remains in venue payload order.

Both book output modes track the latest update's timestamp and the last published book's timestamp.
Replacement snapshots must be at least as recent as the last publication, any CLOB tick
confirmation, and any retained snapshot tick. On the legacy feed, the newest withheld update
advances the latest update mark. A replacement snapshot can precede that mark if it carries the
withheld update's non-empty hash. The [sequenced feed](#market-feed-sequencing) has additional
recovery rules.

- Recovery subscription cycles retain the timestamps and withheld updates' recovery evidence.
- WebSocket and CLOB tick changes retain sequenced books' cursors, timestamps, and withheld update
  evidence. A WebSocket tick change clears the timestamps for a legacy book. A CLOB-confirmed tick
  retains the last publication and establishes a minimum snapshot timestamp from the CLOB book.
- Book-delta unsubscribe, reconnect, and disconnect clear the timestamps except for the publication
  and tick timestamps retained for instruments with a recorded WebSocket or CLOB tick change. A
  retained snapshot tick still keeps that snapshot's timestamp. A WebSocket tick change sets a
  minimum timestamp for snapshots without a tick field until the book is first reseeded.
- After a disconnect, a retained book can still reject snapshots older than its last update.

Equal millisecond timestamps do not establish source order.

#### Quote ticks

The adapter exposes one quote tick subscription type. It does not expose separate subscriptions for
snapshot-derived, price-change-derived, and `best_bid_ask` quotes. Quote, book delta, and trade subscriptions
for the same instrument share one asset-scoped `market` WebSocket subscription. A book delta subscription
alone does not emit quote ticks. Quote output remains gated by an active quote subscription.

| Venue message  | Trigger                                      | Price source                      | Size source                                                           |
| -------------- | -------------------------------------------- | --------------------------------- | --------------------------------------------------------------------- |
| `book`         | Book snapshot                                | Snapshot best bid and ask         | Snapshot best-level sizes                                             |
| `price_change` | Subscribed level update                      | Message `best_bid` and `best_ask` | Changed best-level size; prior size only at matching price, else zero |
| `best_bid_ask` | Top move with `subscribe_new_markets = true` | Direct message best bid and ask   | Maintained-book top or prior quote, depending on book state           |

```mermaid
flowchart LR
    Q[Quote tick subscription] --> W[Asset market WebSocket subscription]
    W -->|book| S[Snapshot quote<br/>prices and sizes]
    W -->|price_change| P[Incremental quote<br/>changed-side size]
    W -->|best_bid_ask<br/>subscribe_new_markets=true| B[Direct top-price quote]
    L[Maintained L2 book<br/>book-delta subscription + effective deltas] -. matching top sizes .-> B
    S --> M[Validate and merge]
    P --> M
    B --> M
    M --> D[Deduplicate prices and sizes]
    D --> T[QuoteTick]
```

All three venue message paths converge on the same quote tick stream. Deduplication compares prices
and sizes with the cached quote regardless of which message type produced it. An unchanged
`book` or `price_change` quote updates the cached timestamp without publication, so older quotes
are rejected, including for quote-only subscriptions.

#### `best_bid_ask` handling

With `subscribe_new_markets` enabled, the venue also sends `best_bid_ask` events when an asset's top of book
moves. Every market connection requests these asset-scoped events. Only the primary connection forwards global
new-market and resolution events. The payload carries prices only, so the adapter selects each side's size as
follows:

- With [effective deltas](#effective-deltas), an active book delta subscription, and book updates not
  gated pending a valid snapshot, a side takes its size from the maintained local book when its top
  price matches. Before the first snapshot, or when the top does not match, its size is zero.
- Without effective deltas, or while book updates are gated pending a valid snapshot, a side
  keeps the previous quote size when its top price matches. A moved or unknown side has zero size.

An unchanged `best_bid_ask` quote does not advance the cached timestamp. Its sizes come from older
messages, so a size update with a slightly earlier venue timestamp is still accepted.

The adapter ignores events older than the cached quote or, with effective deltas, the local
book. It also rejects locked, crossed, out-of-range, and off-grid events.

With a book delta subscription, both modes apply the book timestamp rules above before quote
processing. A snapshot rejected by book hash validation emits no quote.

An empty price, a bid at or below zero, or an ask at or above one is a missing side. By default,
`drop_quotes_missing_side` drops the event. When missing sides are allowed, the missing price uses
the current tick-relative venue bound and its size is zero.

#### Book snapshot validation

When a `book` snapshot includes a non-empty hash and its full preimage, the adapter reproduces it
from the exact wire values and level order. It logs and rejects a mismatch before the snapshot can:

- Install the snapshot levels as a new baseline.
- Emit snapshot-derived deltas or quotes.
- Resume gated book deltas.

For book-delta subscribers, rejecting a decoded `book` message gates `price_change` deltas. Rejections
include hash mismatches, invalid timestamps or levels, an `epoch` without `seq`, and snapshots
the adapter cannot apply. A hash mismatch also drops the comparison book.

- An armed initial or reconnect deadline starts recovery at expiry.
- After a confirmed recovery resubscribe, rejection fails the attempt before its snapshot deadline.
  A stale snapshot can also fail that attempt.
- With no recovery owner or armed deadline, recovery starts immediately.

After a hash mismatch, the next accepted snapshot emits a full `CLEAR` reseed, including with effective deltas.

After exhausting its retry budget, recovery retries at intervals that double from one to fifteen
minutes. For a book with no accepted snapshot in its current book-delta subscription, a confirmed
resubscribe followed by a snapshot timeout skips the rest of the retry budget. A valid snapshot can
complete recovery between attempts.

[Polymarket book messages](https://docs.polymarket.com/market-data/realtime-data) can omit hash inputs
such as `tick_size` and `last_trade_price`. Instrument metadata supplies missing `min_order_size` and
`neg_risk`. If the hash is absent or empty, or a required input is unavailable, the adapter accepts the snapshot
without verification, including after a verified baseline. It does not fill missing mutable inputs
from earlier snapshots: a mismatch against stale metadata does not prove corrupt depth.

An accepted snapshot can resume gated book output even when its hash is unverifiable. Complete-input
hash mismatches still require recovery, which pauses book output; independent `price_change` quotes
remain available.

#### Price change bursts

On the legacy feed, a match can span `price_change` messages with one timestamp. A resting taker remainder
arrives first, followed by one removal per consumed opposite-side level. A `book` event closes the burst.
Each message's `best_bid` and `best_ask` describe the completed match, so intermediate updates can cross
the book until the consumed levels are removed.

A book delta subscription keeps a local book from its first accepted snapshot. When a legacy
`price_change` batch leaves that book crossed, with a bid above an ask, the adapter appends deletes
for the bids above that asset's `best_bid` and the asks below its `best_ask`. The emitted batch then
leaves the book uncrossed, and the venue's later removals of those levels delete nothing.

A level that changes sides at the same price can arrive as one update on the new side, with no removal
for the old side. The book is then locked, with its best bid equal to its best ask. The adapter appends
the same deletes for a locked book only when:

- The message reports both `best_bid` and `best_ask`.
- `best_bid` is below `best_ask`.
- One of them equals the locked price.

Otherwise, the batch passes through unchanged and the book stays locked. Batches that leave the best bid
below the best ask also pass through unchanged.

A `best_bid` of `0` or a `best_ask` of `1` counts as a reported price here: that side is empty at the
venue, so the adapter deletes all of its levels.

For a crossed book, a missing `best_bid` or `best_ask` leaves its side unpruned. An invalid price skips
pruning for both crossed and locked books. The adapter logs a warning whenever the local book stays
locked or crossed, except when a missing price leaves a locked book unchanged.

On the legacy feed, each consecutive hash group emits its normalized deltas with `F_LAST` on its
final record. A change or an empty value in the incremental hash does not trigger recovery.
A lost update can leave depth missing until a fresh snapshot replaces the book.

#### Market feed sequencing

On the [Polymarket NEX market feed](https://docs.polymarket.com/nex/market-feed-sequencing), `book`
snapshots and `price_change` entries can carry a publisher UUID `epoch` and an integer `seq`.
Mirrored outcomes share the market counter. The adapter tracks a separate cursor for each asset.

- An accepted sequenced snapshot sets the cursor. After a cached, unsequenced subscription snapshot,
  the adapter drops sequenced updates older than that snapshot before it adopts a cursor. The first
  accepted sequenced update sets the cursor. If the adapter already knows the publisher, a change
  of epoch still requires recovery.
- The book path drops updates at or below the cursor and snapshots with a lower `seq` in the same epoch.
- The adapter tracks superseded publisher epochs for each asset until reconnect or unsubscribe.
  It drops individual updates and snapshots from those publishers. Cached snapshots and tick
  reseeds retain the publisher history. A publisher change clears the superseded publisher's
  recovery evidence and retains the publication, tick, and unknown-publisher timestamp bounds.
- A gap, an `epoch` change on an incremental update, or a missing `seq` on a frame with an `epoch`
  gates the affected book. A sequenced update older than the timestamp mark also gates the book
  unless the accepted unsequenced snapshot already covers it. This can include the first update
  after a cached snapshot when newer recovery evidence sets the timestamp mark. After cursor
  adoption, an unsequenced update requires recovery. If a new level fails validation or application,
  the adapter gates the book before publishing any part of that batch.
- After a sequenced update is withheld, a snapshot can establish freshness with a newer timestamp,
  a sequence that covers the withheld position in its epoch, or a verified hash that matches the
  withheld update. The last published book, any CLOB tick confirmation, and any retained snapshot
  tick still bound the timestamp. A snapshot in the withheld epoch must also meet its sequence floor.
- A withheld update without a complete position requires a snapshot timestamp strictly later than
  the update mark at the time of the loss. A replay leaves the recovery bounds in place.
- An accepted replacement snapshot resumes publication and clears the withheld evidence.
  Disconnect, book-delta unsubscribe, and reconnect clear the affected cursors, though a retained
  snapshot tick still enforces its same-timestamp sequence floor and drops snapshots from
  superseded publisher epochs.

The adapter validates the complete sequenced group for an asset before applying its levels in wire
order. This path uses the venue's reported changes without synthesizing crossed-book deletions.
Incremental messages omit mutable hash inputs, so their hashes remain unverified.

#### Live recovery validation

The `polymarket-book-stress` harness is a development tool for changes to book synchronization and
recovery. It uses Polymarket public market data, submits no orders, and subscribes one outcome token
from each of the six open, order-accepting markets with the highest 24-hour volume. Each book has
its own connection (`ws_max_subscriptions` is 1).

The harness checks emitted batches against the book stream contract. The adapter's NEX tests cover
sequence gaps and replays separately. The harness uses two oracles to compare the best 20 levels.

- The **same-connection oracle** reconstructs the raw feed and aligns emitted batches with raw
  `book` snapshots or `price_change` updates by event kind and timestamp. An emitted batch with no
  matching raw event fails the check. The oracle skips comparison if it recorded the event but has
  no usable view, for example when conflicting states share the same event kind and timestamp.
  Identical replays remain comparable.
- The **separate-connection oracle** takes the outcome token, publisher `epoch`, and `seq` from
  that raw event and finds an independent snapshot at the same position. Emitted deltas carry no
  venue sequence, and the independent snapshot can have a different timestamp. The oracle skips
  attribution when one timestamp covers different comparison keys or a raw batch includes a sequence
  replay. For legacy frames carrying a non-empty hash and neither `epoch` nor `seq`, it compares
  by hash and timestamp.
  The next comparable update with a strictly newer event timestamp completes the preceding legacy
  burst. An equal-timestamp update replaces its pending sample. Snapshots and skipped batches
  discard unfinished bursts because intermediate updates can carry the final hash.

The same-connection oracle records timestamp regressions even for dropped events, including gated
updates before an older initial snapshot. Independent incremental comparisons resume after a current
snapshot restores the baseline. For samples with a comparison key, `oracle_skipped` counts those
excluded by the timestamp checks.

Each book needs at least one aligned independent comparison per session. Before restart or stop,
the harness waits up to 120 seconds for missing samples, then fails if any remain missing.
A session also fails if a book emits no incremental updates while the venue sends at least 10
`price_change` events newer than its first snapshot that passes the same-connection check.

A quiet book counts as recovered once its snapshot passes the same-connection check. This requires
neither a second venue event nor an independent comparison at that point.

Run it from a network location Polymarket serves. From the repository root, run:

```bash
CARGO_BUILD_JOBS=16 bash scripts/strip-adapter-env.bash \
  cargo test -p nautilus-polymarket --features examples --test polymarket-book-stress -- --timeout 10 --rounds 12
```

`--scenario` selects the run:

- `churn` (default): one phase per round: a broken snapshot hash, a dropped initial snapshot, a
  reconnect while a recovering book is held, dropped snapshots after a reconnect, and a restart
  during recovery.
- `boundaries`: holds a recovering book through the retry budget, then checks the retry ceiling, a
  reconnect at the ceiling, unsubscribe during recovery, held-frame release after unsubscribe, and
  shutdown during a reconnect.
- `disabled`: requires `--timeout 0`, drops each book's resubscription snapshot, checks that a silent book
  does not retry on a snapshot deadline, then restores it with an explicit resubscribe.
- `auto-load`: starts without instrument bootstrap, drops each automatically loaded book's first snapshot,
  and checks that each book recovers. Books without venue updates isolate deadline-driven recovery;
  include quiet books with `--tokens`. Requires a positive `--timeout`.

`--timeout` sets snapshot deadlines in seconds; `0` disables them. `--rounds` defaults to 12.
Use `--tokens` with comma-separated outcome IDs from six distinct open, order-accepting markets instead
of the most traded markets. Include populated quiet books and empty books to cover recovery without ongoing traffic.

Two venue behaviors limit what the harness can force:

- Polymarket never rejects a subscription. An unverifiable `book` event can complete recovery
  before a corrupted replacement arrives. The harness therefore withholds replacement snapshots instead.
- Reconnect replay also resubscribes a recovering book, so the ceiling reconnect check shows prompt
  recovery without isolating the ceiling wake.

The harness requires the market WebSocket channel, the Gamma markets API, and the CLOB API. See
[Stress harnesses](../developer_guide/spec_data_testing.md#stress-harnesses) for the shared flags
and output format.

#### Effective deltas

`compute_effective_deltas` defaults to `false`. Enable it to trade extra processing for smaller
snapshot batches (see [Data client options](#data-client-options)):

- With published comparison state, snapshots emit only net changes: `ADD` for new levels,
  `UPDATE` for resized levels, and `DELETE` with the last known size for removed levels. No-op snapshots emit
  nothing; the final record carries `F_LAST`.
- Without a usable comparison baseline, the adapter emits the full snapshot with `CLEAR` and `F_SNAPSHOT`.
  This includes initial subscription, a shard reconnect, a book-delta unsubscribe, and a
  [tick size change](#tick-size-change-handling). A complete-input snapshot hash mismatch also
  removes the baseline. An incremental parse error removes it for sequenced books or when the last
  snapshot passed hash verification. A sequenced batch that fails grid, application, or crossed-book
  validation also removes it.
- Incremental `price_change` batches update the local comparison state. See
  [price change bursts](#price-change-bursts) for legacy normalization and
  [market feed sequencing](#market-feed-sequencing) for NEX.
- When book deltas are subscribed, the maintained comparison book can supply matching sizes to
  `best_bid_ask` quote ticks. This can change those quote sizes and their unchanged-quote
  suppression, and the carried sizes can affect later `price_change` quotes. Trades are unchanged.

### PolyBolt reference prices

The data client also supports Polymarket's PolyBolt reference-price channels: crypto spot
(`price.crypto`), 60-second Chainlink crypto TWAP (`price.crypto.twap`), and equity, ETF, forex,
metal, and commodity prices (`price.equity`). PolyBolt replaced the legacy RTDS price topics in
October 2026.

PolyBolt requires CLOB L2 API credentials. Set `api_key`, `api_secret`, and `passphrase` on
`PolymarketDataClientConfig`, or export `POLYMARKET_API_KEY`, `POLYMARKET_API_SECRET`, and
`POLYMARKET_PASSPHRASE`. Credentials are optional when no price subscriptions are used.

Explicit credentials and a complete environment set are validated when the data client is constructed.
Malformed credentials fail construction. A partial environment set is ignored with a warning. A price
subscription without credentials is rejected with a configuration error.

Subscribe through generic custom data with a required, non-empty `symbol` metadata value. TWAP
subscriptions also require `window_seconds` equal to `60`, the only window PolyBolt serves:

```python
from nautilus_trader.adapters.polymarket import POLYMARKET_CLIENT_ID
from nautilus_trader.adapters.polymarket import PolymarketCryptoPrice
from nautilus_trader.adapters.polymarket import PolymarketCryptoTwap
from nautilus_trader.adapters.polymarket import PolymarketEquityPrice
from nautilus_trader.model import DataType

crypto_type = DataType(
    PolymarketCryptoPrice.__name__,
    metadata={"symbol": "btcusd"},
)
equity_type = DataType(
    PolymarketEquityPrice.__name__,
    metadata={"symbol": "aapl"},
)
twap_type = DataType(
    PolymarketCryptoTwap.__name__,
    metadata={"symbol": "btcusd", "window_seconds": 60},
)

strategy.subscribe_data(crypto_type, client_id=POLYMARKET_CLIENT_ID)
strategy.subscribe_data(equity_type, client_id=POLYMARKET_CLIENT_ID)
strategy.subscribe_data(twap_type, client_id=POLYMARKET_CLIENT_ID)
```

#### Symbols and values

Symbols are lowercase and USD-quoted, for example `btcusd`, `ethusd`, `aapl`, `eurusd`, or `xauusd`. Matching
is case-insensitive and published symbols are lowercase. At subscription time, the adapter rejects legacy RTDS
spellings `btcusdt` (Binance, USDT-quoted) and `btc/usd` with a hint. PolyBolt would silently serve nothing
for them, and `usdt` would change the quote currency. Crypto spot now defaults to Chainlink USD prices rather
than Binance USDT.

Reference prices use Rust `Decimal` because the venue's exact `full_accuracy_value` can carry up to 18
fractional digits, beyond `Price` precision. Python receives the exact decimal string. Convert it with
`decimal.Decimal`. Spot channels use the display `value` only when the exact field is absent. TWAP never falls
back.

Each sample also carries:

- `source`: The served provider, `chainlink` or `pyth` for crypto. `pyth`, `massive`, or `chainlink` for
  equities.
- `message_timestamp_ms`: The PolyBolt envelope time.

Equity snapshot points omit venue receipt and carried-forward metadata. The adapter sets `received_at_ms=None`
and `is_carried_forward=False`. These defaults do not imply a fresh value.

#### Subscriptions, snapshots, and reconnects

The feed authenticates once per connection, waits for the venue's `authed` acknowledgement, and only then
sends one subscription per `(channel, symbol)`. Every new subscription first receives a two-minute snapshot,
emitted point by point in order, and then live updates. PolyBolt allows 64 subscriptions per connection. The
65th distinct `(channel, symbol)` is rejected with an error.

#### Reconnect replay

After reconnecting, the feed re-authenticates and replays retained subscriptions. A fresh snapshot
can backfill the disconnect interval within its two-minute history. Consumers may receive a burst
with original event timestamps (`ts_event`) and current initialization timestamps (`ts_init`).

Recovery is bounded by snapshot history and replay-admission rules. It does not guarantee lossless history.
Points at or before the last emitted timestamp are suppressed, preventing duplicate emission.

The TWAP replay guard survives reconnects:

- Suppresses repeated and older observations.
- Rejects a different value at the same observation timestamp and logs the channel, symbol,
  timestamp, prior value, and received value at error level.
- Keeps the prior observation authoritative and resumes emission at a newer observation in a subsequent frame.

TWAP snapshot processing stops at the first conflicting or invalid point and discards the rest of that frame.

#### Authentication failures

| Venue error                      | Adapter response                                                    |
| -------------------------------- | ------------------------------------------------------------------- |
| `auth_invalid` or `auth_expired` | Log an error, stop auth frames, and reject the handshake.           |
| `auth_unavailable`               | Retry after a short delay, including during data-client connection. |
| `auth_attempts`                  | Move to a fresh connection.                                         |

A credential rejection during connect fails the connection and tears down the partial session,
including its market socket. Credentials are resolved once at construction: recreate the client
with corrected credentials, because reconnecting the same client retries the rejected ones.

A transient auth outage never takes down the market data socket. The venue allows eight auth frames
per connection, so a prolonged outage moves to a fresh connection before the ninth frame.

#### Sequence gap recovery

Every envelope carries a dense per-channel `seq` that resets on each connection. A gap,
regression, or positive `dropped` count triggers a warning and a fresh snapshot: every subscription
on that channel is unsubscribed and subscribed again. This also applies to a positive `dropped`
count on the first envelope, before a previous sequence is known.

The adapter resets sequence tracking on every reconnect.

The replay guard keeps backfill free of duplicates. The live envelope revealing a gap is still
emitted, so missing points at or before that symbol's newly emitted timestamp are suppressed.
The fresh snapshot can backfill other symbols whose timestamps have not advanced past the missing points.

#### Request pacing and close codes

Subscription and unsubscription requests share a quota that admits one frame every 53 ms,
leaving room under the venue's combined 20-frame-per-second limit. The feed batches recovery for
all affected channels. Multiple pending gaps on a channel coalesce into one resubscription.
Gaps detected during an in-flight resubscription, including its quota wait, queue a follow-up
resubscription for the affected channel.

Shutdown interrupts the server-drain reconnect delay, recovery retry delays, and quota waits.

The venue's close codes follow their documented recovery policies:

- `4001` (authentication failed) stops automatic reconnects. Recreate the data client with
  corrected CLOB API credentials.
- `4002` (slow consumer) uses the shared client's reconnect policy: the first retry after a stable session is
  immediate. Repeated unstable reconnects use exponential backoff and jitter.
- `4003` (server draining) pauses recovery and reconnects once after a uniform random delay in
  `[0, 10]` seconds.
- `4008` (policy violation) logs an error and stops automatic reconnects. The adapter enforces
  auth and subscription limits, so this close can indicate an adapter fault. Investigate and
  correct the rejected request or limit violation before explicitly reconnecting the data client.

Other close codes reconnect with the shared client's backoff.

#### Migrating from RTDS

The RTDS price transport and its public types were removed without compatibility aliases. Update
code and serialized configurations to the new names:

| Previous name               | New name                      |
| --------------------------- | ----------------------------- |
| `PolymarketRtdsCryptoPrice` | `PolymarketCryptoPrice`       |
| `PolymarketRtdsCryptoTwap`  | `PolymarketCryptoTwap`        |
| `PolymarketRtdsEquityPrice` | `PolymarketEquityPrice`       |
| `base_url_rtds`             | `base_url_reference_prices`   |
| `polymarket-rtds-streams`   | `polymarket-polybolt-streams` |

Behavioral changes to account for:

- Reference-price subscriptions now require CLOB L2 credentials (`api_key`, `api_secret`, `passphrase`, or the
  `POLYMARKET_*` environment variables). Explicit fields are validated strictly. Environment variables apply
  only when all three are set. A partial set is ignored with a warning. Thus, clients that never subscribe to
  reference prices still start.
- Crypto symbols are lowercase USD pairs such as `btcusd`. `btcusdt` and `btc/usd` are rejected. Crypto spot
  defaults to Chainlink USD prices rather than Binance USDT, and every sample carries the serving `source`.
- The 30-second TWAP window was removed. `window_seconds` must be `60`. `30` is rejected rather than mapped.
- `value` uses Rust `Decimal` in place of `Price` on crypto and equity samples. Python exposes a decimal
  string on all three types. Equity no longer carries a separate `full_accuracy_value`.

### Runtime instrument loading

Polymarket lists thousands of active markets and new markets appear throughout the day, so preloading
the full universe at startup is rarely practical. The data adapter auto-loads missing instruments on
demand so that strategies can subscribe to markets that are not in the cache:

- For an uncached instrument, these strategy calls register a request with the adapter:

  - `subscribe_quotes`, `subscribe_trades`, and `subscribe_book_deltas`.
  - `subscribe_instrument_status` and `subscribe_instrument_close`.
  - `request_instrument`.

  The adapter waits `auto_load_debounce_ms` (default 100 ms) so concurrent requests coalesce.
- It then issues a single batched Gamma API call. Batches larger than the Gamma `condition_ids`
  query ceiling (about 100) are split across multiple calls and merged.
- Once the instruments are loaded, they are published to the data engine (populating the cache)
  and the deferred subscriptions open their WebSocket subscriptions atomically. A strategy that
  unsubscribes while the auto-load is in flight does not see a spurious subscription opened.

#### Loading configuration

The feature is enabled by default. Disable it by setting `auto_load_missing_instruments=False` on
`PolymarketDataClientConfig`. To preload a known set of markets at startup instead, supply any of
these on `PolymarketInstrumentProviderConfig`:

- `load_ids`
- `filters`
- `event_slugs`
- `market_slugs`
- `event_slug_builder`
- `series_ids`

These scopes compose rather than override each other: filter-driven queries run alongside any
explicit slug or series scope, and `load_ids` loads additively on top. Only the unfiltered
full-universe fetch is suppressed once an explicit scope is present.

#### Periodic instrument refresh

Set `update_instruments_interval_mins` to a positive value to enable periodic refresh.

- **Discovery scopes** configured at startup apply to every periodic refresh.
- **Tracked markets** include cached markets with quote, book-delta, trade, status, or close
  subscriptions, or an active or paused resolution watch. The adapter also looks up tracked markets
  outside the discovery results, even when discovery is unconfigured or fails.

#### Markets awaiting CLOB metadata

Gamma can report a newly listed market before usable outcome IDs are available, or omit it from a
lookup. The selected IDs are `clobTokenIds` for `v1` and `positionIds` for `v2`. Auto-load retries these
Gamma results and fetch failures with bounded exponential backoff plus jitter. It does not query CLOB
`GET /markets/{cid}` to classify hydration.

Both `v1` and `v2` can enter this retry path. A market with a missing or unknown version is skipped
with a warning. Once identified as unsupported, it receives no further retry or closed-market probe.
An initial closed-market probe can discover an unsupported market that the default Gamma lookup omits.

Tune the cadence with `auto_load_max_retries` (default 12), `auto_load_retry_delay_initial_secs` (default
5.0), and `auto_load_retry_delay_max_secs` (default 15.0). The default retry delays total approximately three
minutes. HTTP requests and rate-limit waits add to elapsed time. Set `auto_load_max_retries=0` to disable
retry.

Five-minute markets, such as Up/Down crypto markets, can expire before the venue supplies usable
CLOB metadata. Account for that delay or raise the retry cap. After the retry budget is exhausted,
the adapter logs a condition still missing on Gamma as a terminal miss. Resubscribe after the
market becomes available.

If the configured instrument filters reject an uncached instrument, auto-load drops its pending
subscriptions without further retries or a terminal-miss error. It logs the rejection at DEBUG level.

### Market resolution events

The Rust data client tracks Polymarket exposure by `condition_id` so both YES and NO legs
close together when the venue resolves the market. Position events add open Polymarket binary
option instruments to an internal watchlist. The data client takes a position's instrument from its loaded
set or, failing that, from the shared cache, so wallet positions outside discovery filters also enter the
watchlist. Periodic metadata refresh does not cover a watch taken from the shared cache: it keeps the cached
end date, so a postponed market can time out before it resolves. To keep its deadline current, include the
market in the data client's discovery filters or `load_ids`. Data clients can also watch an instrument
without a position by subscribing to `InstrumentStatus`, `InstrumentClose`, or both.

The subscriptions are independent: a status subscription emits only the status close, while a close
subscription emits only the settlement price. Unsubscribing from one does not remove the other.

#### Subscription ownership and pending instruments

Cached instruments establish a watch when the subscription is accepted. Missing instruments first pass through
auto-loading and the configured instrument filters. Unsubscribing removes only that data owner. Open positions
retain their independent ownership. If loading cannot produce usable metadata, no automatic watch is created.
An accepted unresolved intent can still be checked with an explicit manual resolution selector.

If an outcome arrives while a subscribed instrument is still loading, the client retains that outcome until
its metadata passes the configured filters. Already admitted data and position owners settle immediately. A
pending sibling does not delay them. Completing the pending subscription emits only its requested events and
does not reopen ordinary market-data streams. Unsubscribing its last event type or rejecting its instrument
filter discards the retained outcome.

#### Automatic resolution paths

Once a watched condition expires, the data client waits `resolve_poll_grace_secs`, then polls Gamma
every `resolve_poll_interval_secs` until the condition resolves or
`resolve_poll_max_wait_secs` elapses.

Failed CLOB fallback lookups use per-condition retry delays, starting at 60 seconds and doubling
after each failure up to 15 minutes. Automatic polling skips that condition's CLOB lookup until the
delay elapses. A successful CLOB lookup resets the delay, even if the market remains unresolved.
Gamma polling continues at `resolve_poll_interval_secs` during CLOB backoff.

Manual resolution requests bypass the CLOB delay. Their failed CLOB lookups still increase the delay
for later automatic polls.

| Delivery path         | Configuration and eligibility                                         | Release                                                      |
| --------------------- | --------------------------------------------------------------------- | ------------------------------------------------------------ |
| Auto-load outcome.    | A strict outcome in a fetched Gamma payload, regardless of polling.   | Applied immediately; the auto-load task completes.           |
| Gamma/CLOB polling.   | `resolve_poll_enabled=true`, within the expiration-based poll window. | Resolution, last owner removal, timeout, or shutdown.        |
| Resolution WebSocket. | `subscribe_new_markets=true`, with an active, unpaused data watch.    | Resolution, last data owner removal, timeout, or shutdown.   |
| Manual request.       | Any configuration, using explicit selectors or the watchlist rules.   | Request completion; successful resolution removes the watch. |

The shipped defaults use polling, without a resolution-only WebSocket subscription. Disabling
polling does not enable WebSocket resolution: that path requires `subscribe_new_markets=true`.
With both disabled, later recovery requires a manual request.

WebSocket resolution for `v2` and pending instruments requires Gamma verification. Missing or
nonfinal metadata and retryable request failures use the configured HTTP retry policy. The pending
resolution blocks ordinary data for that condition until verification completes or exhausts retries.
If verification still fails, the client keeps the watch without emitting a close. Recovery then depends
on another resolution event, the expiration-based poll window, or a manual request. Early resolution
can therefore remain unapplied until the scheduled end if retries exhaust and no further event arrives.

These WebSocket ownership rules apply to the data subscription's token, not the independently
configured venue-wide discovery feed. Releasing the token does not disconnect that feed. Valid
resolutions received there still use the shared apply path for existing data and position owners.

#### Winner inference and settlement

Resolution uses strict winner inference:

- For `v1`, Gamma must return a closed binary market with two distinct token IDs, two distinct outcomes,
  and binary `outcomePrices`. UMA status alone does not establish a winner.
- For `v2`, Gamma must report `resolutionStatus="resolved"`, two valid selected position IDs, and exact
  binary payouts in `outcomePrices`. `inactive` and `active` cannot resolve a market. V2 WebSocket
  notifications also require matching Gamma status, payout, asset, and winner evidence.
- If Gamma does not provide a strict CTF result, the client can fall back to CLOB
  `GET /markets/{condition_id}` and use `tokens[].winner`. CLOB-only evidence cannot resolve a V2 market
  or override missing, unknown, or conflicting protocol metadata.
- Non-binary, ambiguous, malformed, or still-unresolved payloads are skipped. They remain on the
  watchlist until the poll window times out or a manual request resolves them.

Auto-loading applies a strict outcome from either its normal lookup or positive closure probe
immediately. An expiration that is future, stale, or missing does not discard an outcome already
obtained. Without a strict outcome, existing expiration deadlines still apply: late subscriptions
do not receive a fresh polling window, and missing expiration does not cause indefinite polling.

Resolution emits events by ownership:

- Position-owned legs emit one `InstrumentStatus` close and one `InstrumentClose`.
- Data-only legs emit whichever event types have active subscriptions.

The winner closes at `1`, the loser at `0`, with close type `InstrumentCloseType.CONTRACT_EXPIRED`. In a live
node, the execution engine settles each open position in the leg at that price. It emits one `PositionClosed`
without an order or fill. The first close applied is authoritative (see
[Settlement at contract expiration](../concepts/positions.md#settlement-at-contract-expiration)).

Settlement does not redeem tokens or claim funds on-chain. The pUSD balance includes the payout
only after redemption, so account balances exclude unredeemed winnings until then. Deposit Wallet
users can redeem CTF and V2 positions with [Position operations](#position-operations).

#### Closure and subscription release

- **Metadata refresh** preserves a tracked market's trading state. If Gamma reports closure before
  the adapter records it and moves an overdue outcome's expiry into the future, the adapter keeps
  the cached expiry so the closure probe can check the market. A later refresh can apply the new
  expiry once closure is recorded.
- **Scheduled expiry** makes an open market eligible for the closure probe. Normal subscriptions can
  stay active until the probe or a resolution path confirms closure.
- **Confirmed closure** stops normal quote, trade, and book-delta streams for both outcomes. Gamma's
  `closed=true` confirms closure even if the payload cannot produce usable instruments. For `v2`,
  `resolutionStatus="resolved"` also stops these streams when `closed=false`. Closure alone does not
  establish a winner or emit settlement events. Existing resolution owners remain available for polling
  or manual recovery. An enabled, unpaused resolution WebSocket may remain until resolution or timeout.
  Later live subscriptions cannot reopen the closed condition.
- **Resolution** uses the same apply path for auto-load outcomes, WebSocket `market_resolved` events,
  automatic polling, and manual requests. Successful resolution emits each admitted owner's event
  types once, removes those owners and the condition's watch, and releases its WebSocket subscriptions.
  Existing pending data intents retain their outcome until admission or cancellation. New subscriptions
  cannot re-enroll the resolved condition. Automatic delivery for pending data subscriptions requires
  instrument-filter admission.

#### Timeout, reconnect, and reset

After `resolve_poll_max_wait_secs`, the watch pauses and releases resolution-only WebSocket ownership,
including when polling is disabled. An open market's independent quote, trade, or book subscriptions are
unaffected by this pause. The client retains settlement metadata and ownership for manual recovery. A manual
request does not restart the automatic deadline.

An **expiry correction** updates the watch deadline, including for closed markets awaiting settlement.
If the corrected deadline is in the future, a paused watch can resume its configured automatic resolution paths.

- **Disconnect**: Stops network work.
- **Reconnect**: Resumes unfinished loading and replays cached, active resolution WebSocket subscriptions.
- **Reset**: Discards retained ownership and outcomes. Requires fresh subscriptions.

#### Manual resolution requests

Use `request_data()` with data type `PolymarketResolveRequest` to force a resolution check. The
request accepts any of these params:

| Param            | Type                 | Description                                                  |
| ---------------- | -------------------- | ------------------------------------------------------------ |
| `condition_id`   | `str`                | Resolve one Polymarket condition.                            |
| `condition_ids`  | `str` or `list[str]` | Resolve one or more Polymarket conditions.                   |
| `instrument_ids` | `str` or `list[str]` | Resolve Polymarket instrument IDs; other venues are ignored. |

If a request omits all selectors, the client uses the watchlist. With automatic polling enabled,
the fallback selects paused or timed-out entries. With automatic polling disabled, it selects all
expired eligible entries, so operators can run the recovery flow manually.

The response payload is custom data with this dictionary shape:

| Key                          | Meaning                                                                   |
| ---------------------------- | ------------------------------------------------------------------------- |
| `requested_condition_ids`    | Deduplicated condition IDs checked by the request.                        |
| `fetched_markets`            | Gamma markets returned across the batched lookup.                         |
| `resolved_markets`           | Conditions with a strict Gamma result or successful CLOB fallback result. |
| `skipped_non_binary_markets` | Gamma markets skipped for non-binary or ambiguous resolution shape.       |
| `clob_fallback_successes`    | Conditions resolved through the CLOB fallback path.                       |
| `emitted_condition_ids`      | Conditions that emitted at least one `InstrumentClose`.                   |
| `failed_condition_ids`       | Conditions where both Gamma and CLOB lookup failed.                       |
| `used_watchlist_fallback`    | Whether the request selected conditions from the watchlist.               |
| `timed_out_watchlist`        | Timed-out watchlist entries seen during fallback selection.               |
| `error`                      | First summary error, if one occurred.                                     |

Redemption is a separate account or execution workflow. Do not extend the data client resolution path to claim
funds. It only publishes market-outcome close events into Nautilus.

### Purging instruments at runtime

Polymarket auto-loads instruments on demand, so a long-running session keeps growing the cache as
markets resolve, new markets appear, and strategies cycle through events. Use `cache.purge_instrument`
to drop markets the strategy no longer tracks. The call removes the instrument record and its
cached market data (order book, quotes, trades, bars). Order and position history remains indexed
until purged separately, preserving realized PnL reporting.

```python
class PolymarketHousekeeping(Strategy):
    def on_position_closed(self, event: PositionClosed) -> None:
        # Drop the market once the position is closed and you have no further interest.
        instrument_id = event.instrument_id
        self.unsubscribe_quotes(instrument_id)
        self.unsubscribe_book_deltas(instrument_id)
        self.cache.purge_instrument(instrument_id)
```

Common triggers on Polymarket:

- A market resolves and produces no further trades.
- An event ends and the strategy rotates off its markets.
- The strategy rotates a fixed-size watchlist and drops the oldest entry.

The purge skips any instrument that still has non-terminal orders (initialized, submitted,
accepted, emulated, released, or inflight) or non-closed positions, so it is safe to call without
coordinating with the execution client. Active WebSocket subscriptions belong to the data engine.
Unsubscribe before purging if you no longer want updates.

The cache also exposes `purge_order`, `purge_position`, `purge_closed_orders`,
`purge_closed_positions`, and `purge_account_events` for trimming closed execution state.
For long-running Polymarket nodes, schedule the bulk purges from `LiveExecutionEngineConfig`
(15 min interval, 60 min buffer is a sensible default). See
[Cache: purging cached data](../concepts/cache.md#purging-cached-data) for the full set.

:::warning
The caller decides when an instrument is no longer needed. Purging an instrument that another
actor, strategy, or engine still relies on causes missing instrument lookups and loses market-data
history.
:::

### Execution

Before starting its WebSocket or initializing account state, the execution client queries unauthenticated
`GET /version`. Startup continues only when the venue reports numeric version `2`. Any other version stops
startup with an unsupported-version error. A missing, malformed, or errored response stops startup with a
version-query failure.

This service version is separate from the market protocol. Before submitting or modifying an order,
the client requires instrument metadata `info["market_version"]` to be `"v1"` or `"v2"`. Otherwise it emits
`OrderDenied` for a submission or `OrderModifyDenied` for a modification. Reload instruments from
discovery if cached instruments lack that metadata.

The execution adapter subscribes once to an account-wide `user` channel for order and trade events.
It does not open market-channel subscriptions for instruments seen during trading.

The shared WebSocket client logs a peer close code and reason before reconnecting. Malformed payload
warnings and venue rejection reasons use the same bounded text handling as HTTP responses. Order
rejections received through WebSocket or reconciliation use the same exact post-only classification
as submit responses.

#### Fill recovery and deduplication

Matched WebSocket fills and their corrections are restored from cached order history and
deduplicated across reconnects. If a trade arrives before its instrument is available, the adapter
leaves it out of the dedup state. A redelivered event or later REST reconciliation can apply it after
instrument loading completes.

The adapter also validates every owned leg of a trade, including its commission, before emitting any
fill for it. If validation fails, it emits no fill for that trade and quarantines it, and a targeted
terminal REST read settles it as described in
[Failed trades and REST resolution](#failed-trades-and-rest-resolution). Replayed WebSocket updates do
not retry a quarantined trade.

#### Terminal quantity normalization

For a tracked resting order or a tracked NEX taker order, the adapter lowers the order quantity to
its actual fills when the `MATCHED` order update and settlement evidence agree. A NEX taker
requires a `PLACEMENT` update.

- With a populated `associate_trades` list, every listed trade must confirm.
- With an absent, null, or empty list, confirmed maker or taker fills for that venue order ID must
  equal both `size_matched` and the tracked filled quantity. A REST-confirmed cancellation,
  a WebSocket cancellation or expiry, or a replacement prevents correction for that venue order.

A hard fault withholds the correction. See [Settlement faults](#settlement-faults). If the
quantities disagree or a leg remains unsettled, the adapter defers the correction. A later
`MATCHED` update or a confirmed trade over WebSocket or REST can resolve the gap.

### Subscription limits

Polymarket does not publish a WebSocket subscription cap in its current rate-limit documentation.
`ws_max_subscriptions` (default 200) is therefore a conservative, self-chosen per-connection
reliability bound rather than a venue-enforced limit: high per-connection subscription counts have
been observed to silently stall a connection.

The adapter enforces the bound by sharding asset subscriptions across a pool of market connections. It opens a
connection only when the existing ones are full. It closes a secondary connection once it owns no assets.

## Rate limiting

Polymarket applies Cloudflare IP limits to its APIs and separate per-signer token buckets to CLOB
order and cancellation requests. The adapter enforces the signer limits in process. All clients
for one signer use the same limiter, which has independent order and cancellation buckets.

### Per-signer CLOB trading limits

The adapter starts each signer at the Standard tier. Polymarket determines tier eligibility from
the maker wallet's cumulative 30-day trading volume, even when the maker differs from the signer,
and refreshes assignments every three hours. The adapter does not calculate eligibility: a
recognized `Poly-RateLimit-Tier` response header selects one of these encoded profiles and updates
both buckets, while an unknown tier is logged and ignored.

| Tier     | 30-day maker volume | Order rate (tokens/s) | Order burst | Cancel rate (tokens/s) | Cancel burst | Negative cancel balance |
| -------- | ------------------- | --------------------: | ----------: | ---------------------: | -----------: | ----------------------- |
| Standard | -                   |                    40 |          60 |                     80 |          120 | Yes                     |
| Copper   | $30,000+            |                    60 |          90 |                    120 |          180 | Yes                     |
| Bronze   | $50,000+            |                    80 |         120 |                    160 |          240 | Yes                     |
| Silver   | $100,000+           |                   200 |         300 |                    400 |          600 | Yes                     |
| Gold     | $500,000+           |                   400 |         600 |                    800 |        1,200 | Yes                     |
| Platinum | $2.5M+              |                   450 |         675 |                    900 |        1,350 | No                      |
| Diamond  | $5M+                |                   525 |         787 |                  1,050 |        1,575 | No                      |
| Elite    | $10M+               |                   600 |         900 |                  1,200 |        1,800 | No                      |

Polymarket also applies a global rate-limit multiplier, which `GET /v1/user/rate-limit-tier` reports.
It scales each tier's order rate, order burst, and cancel rate, rounding down to a minimum of 1. Cancel
burst stays unscaled. As of 2026-12-19, the multiplier is 1.0, so the table values apply unchanged.

The adapter does not read the multiplier. If Polymarket lowers it, the venue can return 429 for
requests that the local buckets admit, and the adapter follows the
[rate-limit response](#rate-limit-responses) headers.

#### Request token costs

Covered requests consume:

| Bucket       | Request                        | Token cost                               |
| ------------ | ------------------------------ | ---------------------------------------- |
| Order        | `POST /order`                  | 1                                        |
| Order        | `POST /orders`                 | Number of orders                         |
| Cancellation | `DELETE /order`                | 1                                        |
| Cancellation | `DELETE /orders`               | Number of submitted order IDs            |
| Cancellation | `DELETE /cancel-all`           | 1 plus successful cancellations          |
| Cancellation | `DELETE /cancel-market-orders` | 1 plus successful matching cancellations |

A request waits for its full token cost. The adapter rejects it locally if that cost exceeds the
current tier's burst, or if an execution command's wait cannot end within its retry budget (see
[Retry classification](#retry-classification)).

- Before each new `DELETE /orders` chunk, the adapter caps its size at the smaller of 1,000 IDs and
  the current tier's burst.
- Cancel-all and cancel-market requests debit one token before the request, then each successful cancellation
  after the response. Standard through Gold tiers can enter cancellation debt. Platinum through Elite tiers
  floor the balance at zero.

#### Rate-limit responses

`Poly-RateLimit-Remaining` can lower the local balance, and `Poly-RateLimit-Reset` extends a rejected
or indebted bucket's wait. The adapter logs `Poly-RateLimit-Warning` responses with the endpoint,
token cost, tier, remaining balance, and reset time.

A trading response with a numeric `Retry-After` blocks later requests in the applicable bucket for at
least that delay. Without `Retry-After`, the retry manager uses its configured exponential backoff.
[Retry classification](#retry-classification) covers retry delays and the submit and cancel results
for 425 and 429.

### Selected IP-based REST limits

Polymarket changes these quotas over time. As of 2026-12-19, the official limits are:

| Endpoint                            | Burst (10s) | Sustained (10 min) | Notes                                       |
| ----------------------------------- | ----------- | ------------------ | ------------------------------------------- |
| General rate limiting               | 15,000      | -                  | Global documented rate limit.               |
| Health check (`/ok`)                | 100         | -                  | Health endpoint.                            |
| CLOB general                        | 9,000       | -                  | Aggregate across CLOB endpoints.            |
| CLOB `POST /order`                  | 5,000       | 120,000            | Single-order submit.                        |
| CLOB `POST /orders`                 | 2,000       | 21,000             | Batch submit (up to 15 orders per request). |
| CLOB `DELETE /order`                | 5,000       | 120,000            | Single-order cancel.                        |
| CLOB `DELETE /orders`               | 2,000       | 15,000             | Batch cancel.                               |
| CLOB `DELETE /cancel-all`           | 250         | 6,000              | Cancel all orders.                          |
| CLOB `DELETE /cancel-market-orders` | 1,500       | 21,000             | Cancel orders for one market.               |
| CLOB `GET /balance-allowance`       | 200         | -                  | Balance and allowance queries.              |
| CLOB API key endpoints              | 100         | -                  | Key management.                             |
| Gamma general                       | 4,000       | -                  | Aggregate across Gamma endpoints.           |
| Gamma `/markets`                    | 300         | -                  | Market metadata.                            |
| Gamma `/events`                     | 500         | -                  | Event metadata.                             |
| Data v2 general                     | 800         | -                  | Aggregate across Data API `/v2` endpoints.  |
| Data `/v2/trades`                   | 300         | -                  | Trade history.                              |
| Data `/v2/positions`                | 200         | -                  | Current positions.                          |

### WebSocket limits

- **CLOB connections**: Polymarket publishes no application-level connection limit for the CLOB
  `/ws/market` and `/ws/user` channels that the adapter uses. Only the beta CLOB channels have
  connection limits.
- **CLOB subscriptions**: The adapter enforces `ws_max_subscriptions` (default 200) by sharding
  subscriptions across a pool of market connections. See [Subscription limits](#subscription-limits).
- **PolyBolt**: The adapter paces subscription and unsubscription requests under a shared quota. See
  [Request pacing and close codes](#request-pacing-and-close-codes).

:::warning
Exceeding the IP-based limits triggers Cloudflare throttling. Requests are queued using sliding
windows rather than rejected immediately, but sustained overshoot can result in HTTP 429 responses
or temporary blocking.
:::

For the latest limits, see the official Polymarket
[CLOB trading rate limits](https://docs.polymarket.com/api-reference/trading-rate-limits) and
[general rate limits](https://docs.polymarket.com/api-reference/rate-limits).

## Limitations and considerations

- Reduce-only orders are not supported.
- Batch submit (`POST /orders`) accepts at most 15 orders per request. The adapter splits larger
  `SubmitOrderList` commands into sequential 15-order chunks.
- Batch cancel (`DELETE /orders`) accepts at most 1,000 order IDs per request. The adapter also limits each
  new chunk to the signer's current cancellation burst. It recomputes that limit before each chunk.
- Position reports omit balances below 0.01 shares. Do not treat an omitted report as proof that a dust
  position is flat. A sub-minimum residual cannot be exited through the market's minimum order size. Active
  markets commonly report a minimum of five shares. Position reconciliation therefore tolerates differences
  through 0.009999 shares and reconciles differences of 0.01 shares or more.

## Client configuration

Rust structs and Python classes expose the same client configuration. The only Rust-only fields
are the programmatic `filters` and `new_market_filter` trait objects on
`PolymarketDataClientConfig`.

### Data client options

Class/struct: `PolymarketDataClientConfig`.

| Option                                | Default   | Description                                                                                   |
| ------------------------------------- | --------- | --------------------------------------------------------------------------------------------- |
| `instrument_config`                   | `None`    | Bootstrap scope, passed as `PolymarketInstrumentProviderConfig`.                              |
| `filters`                             | `[]`      | Rust-only instrument filters applied during loading and discovery.                            |
| `base_url_http`, `base_url_ws`        | `None`    | Override the CLOB HTTP or WebSocket endpoint.                                                 |
| `base_url_gamma`, `base_url_data_api` | `None`    | Override the Gamma or Data API endpoint.                                                      |
| `base_url_reference_prices`           | `None`    | Override the PolyBolt reference-price endpoint.                                               |
| `api_key`, `api_secret`, `passphrase` | `None`    | CLOB L2 credentials for PolyBolt price channels; fall back to `POLYMARKET_*` variables.       |
| `proxy_url`                           | `None`    | HTTP or HTTPS proxy for every data transport.                                                 |
| `http_timeout_secs`                   | `60`      | HTTP timeout in seconds.                                                                      |
| `gamma_http_max_retries`              | `3`       | Gamma client retries per HTTP request. `0` disables these retries.                            |
| `ws_timeout_secs`                     | `30`      | Positive WebSocket timeout in seconds per connection attempt, including reconnects.           |
| `ws_max_subscriptions`                | `200`     | Per-connection subscription cap; the market pool shards across connections at this bound.     |
| `update_instruments_interval_mins`    | `60`      | Interval (minutes) between instrument catalog refreshes. `None` disables periodic refresh.    |
| `subscribe_new_markets`               | `false`   | Subscribe to discovery and resolution events; also enables `best_bid_ask` quote ticks.        |
| `new_market_filter`                   | `None`    | Rust-only filter applied to newly discovered markets before instrument emission.              |
| `new_market_fetch_max_concurrency`    | `8`       | Bound concurrent market fetches from discovery events.                                        |
| `drop_quotes_missing_side`            | `true`    | Drop quotes that do not contain both a bid and an ask.                                        |
| `compute_effective_deltas`            | `false`   | Emit net snapshot changes when prior book state exists.                                       |
| `auto_load_missing_instruments`       | `true`    | Load unknown instruments for supported requests and subscriptions.                            |
| `auto_load_debounce_ms`               | `100`     | Window in milliseconds for coalescing concurrent auto-load requests.                          |
| `auto_load_max_retries`               | `12`      | Retry transient Gamma loads with missing CLOB metadata or fetch failures; `0` disables retry. |
| `auto_load_retry_delay_initial_secs`  | `5.0`     | Initial auto-load retry delay in seconds.                                                     |
| `auto_load_retry_delay_max_secs`      | `15.0`    | Maximum auto-load retry delay in seconds.                                                     |
| `resolve_poll_enabled`                | `true`    | Poll expired watched conditions for resolution.                                               |
| `resolve_poll_interval_secs`          | `30`      | Interval (seconds) between resolution polls.                                                  |
| `resolve_poll_grace_secs`             | `10`      | Delay in seconds after expiry before polling begins.                                          |
| `resolve_poll_max_wait_secs`          | `1,800`   | Pause automatic polling after this many seconds from expiration.                              |
| `transport_backend`                   | `Sockudo` | WebSocket transport implementation.                                                           |
| `book_snapshot_timeout_secs`          | `10`      | Snapshot wait in seconds; `0` disables these deadlines.                                       |
| `book_stale_check_interval_secs`      | `5`       | Interval (seconds) between book feed staleness checks.                                        |
| `book_stale_threshold_secs`           | `0`       | Maximum book feed silence in seconds before reporting stale; `0` disables the monitor.        |

The HTTP transport can still replay Gamma requests after certain HTTP/2 errors. Auto-load and
market resolution use separate retry policies.

Auto-load retry delays must be finite and nonnegative, and the maximum must be at least the initial delay.
Both must fit in a Rust duration after adding up to 25% jitter. A zero delay permits an immediate retry;
use `auto_load_max_retries=0` to disable retries.

Rust builders, `Default`, deserialization, and Python constructors all default to a 60-minute instrument
refresh interval. To disable refresh in a Rust builder, use `.update_instruments_interval_mins(None)`;
Python callers pass `update_instruments_interval_mins=None`.

`ws_timeout_secs` applies to market and PolyBolt WebSockets. It also bounds sends waiting for
reconnection. Use a value above the 5-second maximum reconnect backoff. Each connection attempt
starts a new timeout, so the total connection time can exceed this value.

### Execution client options

Class/struct: `PolymarketExecutionClientConfig`.

| Option                                              | Default               | Description                                                                                                           |
| --------------------------------------------------- | --------------------- | --------------------------------------------------------------------------------------------------------------------- |
| `account_id`                                        | `POLYMARKET-001`      | Account identifier for this execution client.                                                                         |
| `private_key`                                       | `POLYMARKET_PK`       | EIP-712 signing key.                                                                                                  |
| `api_key`, `api_secret`, `passphrase`               | environment variables | CLOB L2 authentication credentials.                                                                                   |
| `funder`                                            | `POLYMARKET_FUNDER`   | Funding wallet; must equal the signer for EOA mode and differ from it for smart-wallet modes.                         |
| `signature_type`                                    | `Eoa`                 | `Eoa`, `PolyProxy`, `PolyGnosisSafe`, or `Poly1271`.                                                                  |
| `signer_type`                                       | `Owner`               | `Owner` or `Session`; sessions require explicit credentials and `Poly1271`.                                           |
| `base_url_http`, `base_url_ws`, `base_url_data_api` | `None`                | Override the respective production endpoint.                                                                          |
| `base_url_gamma`                                    | `None`                | Override the Gamma endpoint used to load wallet instruments during connect.                                           |
| `proxy_url`                                         | `None`                | HTTP or HTTPS proxy for every execution transport.                                                                    |
| `http_timeout_secs`                                 | `60`                  | HTTP timeout in seconds.                                                                                              |
| `max_retries`                                       | `3`                   | Retries for single-order submit/cancel requests, cancel-market requests, and each batch-cancel chunk.                 |
| `retry_delay_initial_ms`                            | `1,000`               | Initial retry delay in milliseconds.                                                                                  |
| `retry_delay_max_ms`                                | `10,000`              | Maximum backoff delay in milliseconds. A longer `Retry-After` still applies.                                          |
| `heartbeat_enabled`                                 | `false`               | Send an authenticated order-safety heartbeat immediately after execution readiness and every five seconds thereafter. |
| `transport_backend`                                 | `Sockudo`             | WebSocket transport implementation.                                                                                   |
| `instrument_config`                                 | `None`                | Same `PolymarketInstrumentProviderConfig` as the data client. Unmapped records use its `load_ids`.                    |

#### Order-safety heartbeats

Use `heartbeat_enabled` only for a dedicated automated execution process. Give each heartbeat-owning process
dedicated CLOB API credentials. Enable it only if all orders under those credentials should be canceled when
that process stops responding.

:::warning
A normal disconnect stops heartbeats and causes cancellation after the venue timeout. Leave
`heartbeat_enabled` disabled when orders must survive client shutdown or another process uses the
same CLOB API credentials.
:::

Enabling this option starts Polymarket's order-safety heartbeat contract for those credentials.
Polymarket cancels their open orders when it does not receive a heartbeat within 10 seconds, with
an additional 5-second buffer.

The adapter sends the first empty heartbeat ID, chains each returned ID, and uses a replacement ID
from an HTTP 400 response to resynchronize. The execution client reports as disconnected until the
first heartbeat is acknowledged. It also reports as disconnected after any of these failures:

- Authentication or venue rejection.
- Two consecutive retryable request failures.
- A request or retry delay that cannot finish with a one-second margin before the 10-second safety deadline.

After such a failure, explicitly disconnect and reconnect the client to restore heartbeats.

### Proxy routing

Set `proxy_url` to apply one HTTP or HTTPS proxy to every transport owned by that client. The data
client routes CLOB HTTP, Gamma HTTP, Data API HTTP, the market WebSocket pool, and PolyBolt through the
proxy. The execution client routes authenticated CLOB HTTP, Gamma HTTP, Data API HTTP, and the authenticated
user WebSocket through it. Configure the same value on both clients when running data and execution
together.

SOCKS URLs and malformed URLs fail configuration validation. When `proxy_url` is `None`, the adapter does not
configure an explicit proxy: HTTP uses environment proxy settings and WebSockets connect directly. Treat
credential-bearing proxy URLs as secrets because serialized configs contain the supplied URL. Python exposes
only `has_proxy_url`. Configuration `Debug` output and transport diagnostics redact proxy credentials.

### Instrument provider options

Use the same `PolymarketInstrumentProviderConfig` as `instrument_config` on both clients. Set its
`load_ids` to the instruments the execution client trades. Provider discovery settings alone do not
scope reconciliation: both clients can populate the shared cache.

Each `load_ids` entry has the form `<condition_id>-<selected_id>.POLYMARKET`: the condition ID is a
`0x`-prefixed 32-byte hex value, and the selected CTF token or V2 position ID is a decimal unsigned 256-bit integer. A raw token ID,
condition ID, slug, or instrument ID for another venue fails validation. Copy `instrument.id` from
loaded market metadata rather than constructing it from a display name.

`load_ids` is the only reconciliation scope. When that set is non-empty, unmapped records
outside it are expected absences. When `load_ids` is unset or empty, every open order and position
is in scope.

For unmapped open orders and positions inside either scope, the adapter checks the market protocol on
CLOB after applying account ownership, instrument filters, and position dust and resolved-balance
exclusions. It skips rows for unsupported markets with a warning. An unmapped supported `v1` or `v2` row
or a failed version lookup still fails the report request.

During each connection setup, including when startup reconciliation is disabled, the execution client reads
the wallet's open orders and, for `Owner` signers, its positions, and applies these scope rules. It loads
missing supported `v1` and `v2` instruments by condition ID from open and closed Gamma markets, independently
of discovery filters, and emits them as instrument events. `LiveNode::run()` caches them before startup
reconciliation, and instrument subscribers receive them. The adapter does not subscribe to market data for
them.

- **Failures**: A failed lookup, a lookup that exceeds 15 seconds, or missing Gamma metadata logs a warning
  and does not fail the connection. Startup reconciliation fails for an in-scope open order or position whose
  instrument is still missing. If the node's `timeout_connection` expires during the lookup, startup fails with
  an `exec-connect timeout` instead.
- **Large wallets**: The client checks each missing market on CLOB in turn, so a wallet with many markets
  outside discovery can exceed the budget. Set `load_ids` or widen discovery to cover those markets.
- **Timing**: The client loads instruments only for records that exist at connect.

The cache includes metadata needed to understand existing exposure. Strategies must apply their own
entry scope rather than treating every cached or published instrument as an entry candidate.

For reconciliation, older cached instruments without a `market_version` key can use the `version`
in their saved `gamma_market` JSON when its `conditionId` matches the cached condition. The same
protocol and Combo validation still applies. An explicit invalid `market_version` is never replaced
by this fallback, and the cache is not rewritten. Without usable protocol evidence, cached open
orders and positions are skipped with a warning and confirmed trades fail fill-report generation.
Reload old cached instruments before submitting or modifying orders.

`event_slugs`, `market_slugs`, `series_ids`, `filters`, and `event_slug_builder` discover instruments. They do
not classify unmapped records. A node that scopes discovery with those fields and still wants scoped
reconciliation must also set `load_ids`.

| Option               | Default | Description                                             |
| -------------------- | ------- | ------------------------------------------------------- |
| `load_all`           | `false` | Load the full venue catalog at startup.                 |
| `load_ids`           | `None`  | Load exact Nautilus instrument IDs.                     |
| `filters`            | `None`  | Validated Gamma market keyset filters.                  |
| `event_slugs`        | `None`  | Resolve all markets for the listed events at bootstrap. |
| `market_slugs`       | `None`  | Load the listed Gamma market slugs at bootstrap.        |
| `event_slug_builder` | `None`  | Rust-backed Up/Down event-slug generator.               |
| `series_ids`         | `None`  | Load markets for the listed Gamma series at bootstrap.  |
| `log_warnings`       | `true`  | Emit provider warnings.                                 |
| `use_gamma_markets`  | `false` | Reserved compatibility field with no additional effect. |

#### Gamma query filters

The adapter uses the Gamma market and event keyset endpoints. It validates filters before
the first HTTP request, follows `next_cursor`, and applies the endpoint page ceilings of 100 markets
and 500 events.

**Market keyset fields**:

| Class         | Fields                                                                                                                                                                                                                                                                                                                    |
| ------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Scalar        | `limit`, `order`, `ascending`, `closed`, `decimalized`, `liquidity_num_min`, `liquidity_num_max`, `volume_num_min`, `volume_num_max`, `start_date_min`, `start_date_max`, `end_date_min`, `end_date_max`, `related_tags`, `tag_match`, `cyom`, `rfq_enabled`, `uma_resolution_status`, `game_id`, `include_tag`, `locale` |
| Repeated      | `id`, `slug`, `clob_token_ids`, `condition_ids`, `question_ids`, `market_maker_address`, `tag_id`, `sports_market_types`                                                                                                                                                                                                  |
| Compatibility | `active`, `archived`                                                                                                                                                                                                                                                                                                      |
| Alias         | `is_active`                                                                                                                                                                                                                                                                                                               |
| Client only   | `offset`, `max_markets`                                                                                                                                                                                                                                                                                                   |

The provider `filters` dictionary accepts only market fields. Rust callers configure event discovery with
`EventParamsFilter` and `GetGammaEventsParams`. Event-only fields such as `live` or `tag_slug` are not valid
provider dictionary keys.

**Event keyset fields**:

| Class         | Fields                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| ------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Scalar        | `limit`, `order`, `ascending`, `closed`, `live`, `featured`, `cyom`, `title_search`, `liquidity_min`, `liquidity_max`, `volume_min`, `volume_max`, `start_date_min`, `start_date_max`, `end_date_min`, `end_date_max`, `start_time_min`, `start_time_max`, `tag_slug`, `related_tags`, `tag_match`, `event_date`, `event_week`, `featured_order`, `recurrence`, `parent_event_id`, `include_children`, `partner_slug`, `include_chat`, `include_template`, `include_best_lines`, `locale` |
| Repeated      | `id`, `slug`, `tag_id`, `exclude_tag_id`, `series_id`, `game_id`, `created_by`                                                                                                                                                                                                                                                                                                                                                                                                            |
| Compatibility | `active`, `archived`                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| Client only   | `offset`, `max_events`                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |

**Filter values and validation**:

Repeated fields are sent as repeated query keys. `offset` is applied across returned keyset pages and is never
sent to Gamma. `max_markets` caps markets locally, with each binary market normally producing two instruments.
`max_events` caps events locally. Each event can contain many markets. `condition_ids` accepts at most 100
values, and event `tag_id` values cannot overlap `exclude_tag_id` values.

Native Rust provider `filters` entries must be strings. Mapping-shaped Python configs also accept `bool`,
`int`, finite `float`, string, or lists of those scalars. Conversion ignores `None` entries.

`is_active=true` supplies `active=true`, `archived=false`, and `closed=false`. Explicit values override
those defaults. Unknown keys, malformed values, empty lists, invalid date or numeric bounds, and
invalid combinations raise `ValueError` during Python config conversion.

See the official [market keyset](https://docs.polymarket.com/api-reference/markets/list-markets-keyset-pagination)
and [event keyset](https://docs.polymarket.com/api-reference/events/list-events-keyset-pagination)
references for the venue contract.

#### Filter scopes

Filters come in two forms: the `filters` map on `PolymarketInstrumentProviderConfig`, and Rust
`InstrumentFilter`s registered on the client. Registered filters take precedence: when both are
present the `filters` map is ignored and the provider logs a warning.

A filter that sources markets is a complete bootstrap scope on its own and does not need
`load_all` or a slug or series scope alongside it. A registered filter sources markets when it
supplies any of:

- Market or event slugs
- Gamma market query params
- Gamma event params
- Search params

A non-empty `filters` map qualifies on the same basis. A filter that only accepts or rejects
instruments, such as `PredicateFilter`, refines another source's results and still needs one of
those alongside it.

#### Event slug builder

The adapter treats Python as a configuration, factory, and user strategy boundary. Provider, data, and
execution operations run in Rust. `event_slug_builder` therefore accepts a Rust-backed
`PolymarketUpDownEventSlugConfig`. It does not accept Python callable paths.

Use this for predictable Polymarket Up/Down event slugs without downloading the full venue
catalog. The builder emits slugs with the pattern
`{asset}-updown-{interval_mins}m-{unix_timestamp}` for the configured window of aligned periods.

```python
from nautilus_trader.adapters.polymarket import PolymarketInstrumentProviderConfig
from nautilus_trader.adapters.polymarket import PolymarketUpDownEventSlugConfig

instrument_config = PolymarketInstrumentProviderConfig(
    event_slug_builder=PolymarketUpDownEventSlugConfig(
        assets=["btc"],
        interval_mins=5,
        periods=3,
        start_offset_periods=0,
    ),
)
```

Explicit `event_slugs` and builder-generated slugs load together. Duplicate slugs are requested once
per load. The combined list keeps explicit slugs first.

For custom event patterns, pass explicit `event_slugs`, pass direct `market_slugs`, scope by
`series_ids`, or add a Rust filter or builder. The adapter rejects Python callable
`event_slug_builder` values so adapter operations do not cross into Python during live trading.

#### Series IDs

A Gamma *series* groups a recurring market family, such as the 5-minute Up/Down crypto intervals or
a daily weather market. Scoping by `series_ids` loads the markets of every active, unresolved event
in those series, which avoids reconstructing slugs client-side as each interval rolls over:

```python
from nautilus_trader.adapters.polymarket import PolymarketInstrumentProviderConfig

instrument_config = PolymarketInstrumentProviderConfig(
    series_ids=[10684, 10192],
)
```

The provider resolves each series through the Gamma events endpoint with `active=true` and
`closed=false`, then loads the markets of the matching events. Because the query is re-evaluated on
every refresh, pairing `series_ids` with `update_instruments_interval_mins` on the data client keeps
a rolling family of markets current without any slug arithmetic.

Find the series ID for a market family in the `series` field of its Gamma event payload.

## Python discovery and historical data

The Python package exports a Rust-backed `PolymarketDataLoader` for public discovery,
instrument construction, and historical trades. It uses the Rust Gamma, CLOB, and Data API clients,
so it does not require trading credentials or run networking in Python.

### Market loading

All network methods are asynchronous. Build a loader from a market slug and select its outcome token
by index:

```python
from nautilus_trader.adapters.polymarket import PolymarketDataLoader

loader = await PolymarketDataLoader.from_market_slug(
    "will-jd-vance-win-the-2028-us-presidential-election",
    token_index=0,
)

instrument = loader.instrument
token_id = loader.token_id
condition_id = loader.condition_id
```

### Resolution metadata

`instrument` is a normalized `BinaryOption`. When the source fields are available, resolution data
is retained as follows:

| Data                       | `instrument.info`      | `resolution_metadata`                |
| -------------------------- | ---------------------- | ------------------------------------ |
| Market description         | `description`          | -                                    |
| Event start                | `event_start_time`     | -                                    |
| Market end                 | `end_date`             | -                                    |
| Resolution source          | `resolution_source`    | `resolutionSource`                   |
| Crypto resolution config   | `crypto_market_config` | -                                    |
| Raw Gamma market JSON      | -                      | `gamma_market`                       |
| Raw Gamma event JSON       | -                      | `gamma_event` (event loading)        |
| Closed state               | -                      | `closed`                             |
| Closure time               | -                      | `closedTime`                         |
| UMA resolution status      | -                      | `umaResolutionStatus`                |
| V2 resolution status       | -                      | `resolutionStatus`                   |
| Market protocol            | `market_version`       | `version`                            |
| Token outcome/winner state | -                      | `tokens` with `outcome` and `winner` |

For CTF (`v1`) loaders, inspect the CLOB lifecycle snapshot after a backtest or simulation:

```python
metadata = loader.resolution_metadata
winner = next(
    (token["outcome"] for token in metadata["tokens"] if token["winner"]),
    None,
)
```

For `v2`, verify `resolutionStatus` and the selected outcomes' binary `outcomePrices` in `gamma_market`
according to the [resolution rules](#market-resolution-events). CLOB winner flags alone do not establish a V2 winner.

### Event loading

An event factory returns one loader for each market in a supported event:

```python
loaders = await PolymarketDataLoader.from_event_slug(
    "how-many-fed-rate-cuts-in-2026",
    token_index=1,
)
```

`token_index` selects an outcome in Gamma order, using `clobTokenIds` for `v1` or `positionIds` for `v2`.
A negative index or an index outside that list raises `ValueError`. Construction also fails when Gamma
has no matching slug, its selected IDs are missing or invalid, or CLOB has no usable matching tokens.
Gamma and CLOB must agree on the supported protocol (`v1` or `v2`), condition ID, and each outcome's
selected ID and label. The loader rejects conflicts instead of replacing Gamma identifiers with CLOB
identifiers. If any market in an event is unsupported, the event factory raises `ValueError` and returns
no loaders.

### Public discovery

Static query methods return stable Python mappings and lists while Rust owns validation and
pagination. JSON values map to Python as follows:

| JSON value        | Python value      | Scope                                                                    |
| ----------------- | ----------------- | ------------------------------------------------------------------------ |
| Fractional number | `decimal.Decimal` | Includes nested event markets, fee schedules, and CLOB rewards           |
| Integer           | `int`             | A financial field can be `int` or `Decimal`, depending on its JSON token |
| String            | `str`             | JSON-encoded strings such as `outcomePrices` are not parsed further      |
| Null              | `None`            | Preserves absence                                                        |

Use decimal operands when calculating with these values. Python does not mix `Decimal` and `float` arithmetic.
The Gamma competitiveness score is returned as `Decimal` after an approximate Rust floating-point conversion.

```python
market = await PolymarketDataLoader.query_market_by_slug("some-market")
details = await PolymarketDataLoader.query_market_details(market["conditionId"])
event = await PolymarketDataLoader.query_event_by_slug("some-event")

markets = await PolymarketDataLoader.query_markets(
    filters={
        "is_active": True,
        "tag_id": [21, 42],
        "order": "volume",
        "max_markets": 200,
    },
)
events = await PolymarketDataLoader.query_events(
    filters={
        "active": True,
        "closed": False,
        "max_events": 100,
    },
)
tags = await PolymarketDataLoader.query_tags()
results = await PolymarketDataLoader.query_search(
    "bitcoin",
    events_status="active",
    limit_per_type=20,
)
```

Market and event filter dictionaries use the fields listed under
[Gamma query filters](#gamma-query-filters). The provider config accepts only the market fields,
while `query_events` accepts the event fields. Unknown or malformed filters raise `ValueError`
before any request.

### Historical trades

`load_trades` returns normalized `TradeTick` objects in chronological order:

```python
from datetime import UTC, datetime, timedelta

end = datetime.now(UTC)
start = end - timedelta(days=1)

trades = await loader.load_trades(
    start=start,
    end=end,
    limit=1_000,
)
```

#### Time window and pagination

The window is inclusive. The Data API records trade timestamps in whole seconds, so Rust keeps all
trades in the `start` and `end` boundary seconds.

The v2 condition feed serves a [fixed three-year window](https://data-api.polymarket.com/v2/docs) and ignores
`start`/`end` bounds, so the adapter never sends them and filters the window locally instead. The feed serves
pages newest-first. With a `start` bound the walk continues until a whole page precedes `start`:

| Request         | Meaning of `limit`                     | Walk termination                                                                                           |
| --------------- | -------------------------------------- | ---------------------------------------------------------------------------------------------------------- |
| With `start`    | Earliest matching trades in the window | A whole page precedes `start`, or the cursor exhausts                                                      |
| Without `start` | Most recent matching trades            | The matching-trade count reaches `limit`; without `limit`, the 10,000-row walk cap; or the cursor exhausts |

#### Retention and request limits

When the cursor exhausts and `start` predates the approximate three-year retention horizon,
Rust logs a warning that results may be incomplete. History outside the venue's retention window
cannot be recovered through this feed.

A request with neither `start` nor `limit` stops after a page brings the retained count to at least 10,000
window-matching rows. It returns the newest partial results with a logged warning. The final page can add up
to 999 rows beyond that threshold.

An end-only request traverses all pages newer than `end` before collecting matching trades.
Its duration therefore grows with the volume newer than `end`: the cap bounds retained history,
not the number of requests.

### Closed market cleanup

Gamma `endDate` is a scheduled end, not proof that trading stopped. The client removes live state
after a positive `closed=true` or, for `v2`, `resolutionStatus="resolved"`. A V2 resolved status is terminal
even when Gamma still reports `closed=false`.

The closure check runs on every resolve-poll tick for expired cached instruments still reported
open. It retries failed requests on the next tick, so request failures or delayed venue data can
delay retirement beyond one cycle. A failed condition ID batch does not discard the closures
confirmed by the other batches. If both Gamma lookups omit a market, the client keeps it because
closure was not observed.

Only live instruments carry this state. The historical data loader reports terminal state through
`resolution_metadata` instead, so a backtest cannot see a market's current closure through
`instrument.info`.

## Contributing

To contribute features or fixes to the Polymarket adapter, see the
[contributing guide](https://github.com/nautechsystems/nautilus_trader/blob/develop/CONTRIBUTING.md).
