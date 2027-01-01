# Glossary

## Components

- **Account**. Trading or wallet state that tracks balances and any applicable margin.
  See [Accounting](accounting.md).
- **Adapter**. Integration that translates a venue or data provider's protocol into Nautilus data and
  execution types. See [Adapters](adapters.md).
- **Cache**. In-memory store for trading state and recent market data. See [Cache](cache.md).
- **Data actor**. Component that requests and subscribes to data, handles events, and manages its own state.
  See [Actors](actors.md).
- **Data client**. Adapter component that handles market data requests and subscriptions.
  See [Data clients](adapters.md#data-clients).
- **Data engine**. Core component that manages data requests and subscriptions and routes data to consumers.
  See [DataEngine](architecture.md#dataengine).
- **Execution algorithm**. Component that manages how a primary order executes, for example by splitting it
  into smaller orders. See [Execution algorithms](execution/index.md#execution-algorithms).
- **Execution client**. Adapter component that translates order commands and processes venue execution
  updates. See [Execution clients](adapters.md#execution-clients).
- **Execution engine**. Core component that routes execution commands and applies order events.
  See [ExecutionEngine](architecture.md#executionengine).
- **Message bus**. Infrastructure that routes data, commands, and events between components.
  See [Message Bus](message_bus.md).
- **Portfolio**. Component that maintains account and position-derived state, including exposure and
  profit and loss. See [Portfolio](portfolio.md).
- **Risk engine**. Core component that validates orders against trading state, limits, and available funds.
  See [RiskEngine](architecture.md#riskengine).
- **Strategy**. Component that builds on data actor capabilities and adds order management.
  See [Strategies](strategies.md).

## Instruments and market data

- **Aggressor side** (`AggressorSide`). Identifies whether the buyer or seller initiated a trade by
  taking liquidity, when known. See [Aggressor sides](backtesting/trade-execution.md#aggressor-sides).
- **Bar**. Open, high, low, close, and volume data for a defined aggregation.
  See [Bar](data/bar.md).
- **Best bid and offer (BBO)**. The highest bid and lowest ask in a book, also called the top of book.
  See [Book types][book-types].
- **Bid-ask spread**. The best ask price minus the best bid price.
  See [Accessing the book](order_book.md#accessing-the-book).
- **Continuous future**. Derived series that joins successive futures contracts using specified rolls and
  price adjustments. See [Continuous Futures](continuous_futures.md).
- **Data request**. A finite retrieval of data with a correlated response.
  See [Requesting data](adapters.md#requesting-data).
- **Instrument**. Specification for a market entity such as a tradable asset, contract, reference index,
  or local synthetic market.
  See [Instruments](instruments/index.md).
- **Instrument ID** (`InstrumentId`). Nautilus symbol and venue joined by a period.
  See [Symbology](instruments/index.md#symbology).
- **Market-by-order (MBO)**. Book data that tracks individual resting orders by order ID. Nautilus
  uses `L3_MBO` for this book type. See [Book types][book-types].
- **Market-by-price (MBP)**. Book data that aggregates quantities by price level. Nautilus uses
  `L1_MBP` for top of book and `L2_MBP` for depth by price. See [Book types][book-types].
- **Order book**. View of public bid and ask liquidity for an instrument.
  See [Order Book](order_book.md).
- **Own order book**. View of the system's own eligible orders, including orders awaiting venue acceptance.
  See [Own order book](order_book.md#own-order-book).
- **Quote tick**. Best bid and ask prices and sizes for an instrument at an event time.
  See [QuoteTick](data/quote_tick.md).
- **Subscription**. Registration to receive a stream of updates.
  See [Subscribing to data](adapters.md#subscribing-to-data).
- **Tick size**. Minimum price step at a given price. A tick scheme can vary the step by price range.
  See [Tick schemes](instruments/index.md#tick-schemes).
- **Trade tick**. Market data record with a trade price and size. It can represent an individual match,
  aggregated trades, or a synthetic trade. See [synthetic trade replay](backtesting/bar-execution.md#replay-last-bars-as-trades)
  and [Binance aggregate trades](../integrations/binance.md#bars-and-historical-market-data).

## Orders and execution

- **Active local order**. Order at `INITIALIZED`, `EMULATED`, or `RELEASED`.
  See [Order terminology][order-terminology].
- **Aggressive and passive execution**. Aggressive execution takes available liquidity. A passive order
  rests on the book and can provide liquidity to an incoming order. See [Order terminology][order-terminology].
- **Client order ID** (`ClientOrderId`). Order identifier on the Nautilus side of the venue boundary.
  See [Execution policies](execution/policies.md#persistence-before-transport).
- **Closed order**. Order in a terminal status, such as `FILLED`, `CANCELED`, or `REJECTED`.
  See [Order terminology][order-terminology].
- **Emulation trigger** (`emulation_trigger`). Order setting that enables local emulation and selects the
  market data the emulator monitors for release. See [Emulated orders](orders/emulated.md).
- **Execution report**. Venue evidence about order status, fills, or positions that reconciliation can apply.
  See [Reconciliation reports](execution/reconciliation.md#reconciliation-reports).
- **External order**. Order created during reconciliation from venue evidence. This includes an untracked
  venue order or a synthetic order created to align positions.
  See [Order ownership and tags](execution/reconciliation.md#order-ownership-and-tags).
- **Fill**. An execution against an order for part or all of its quantity.
  See [OrderFilled](events/order_filled.md).
- **In-flight order**. Order with an unset emulation trigger and status `SUBMITTED`, `PENDING_UPDATE`,
  or `PENDING_CANCEL`.
  See [Order terminology][order-terminology].
- **Limit order**. Order that can execute at its limit price or better.
  See [Limit](orders/limit.md).
- **Liquidity side** (`LiquiditySide`). Role of an order in a fill, when known. A maker supplies liquidity,
  and a taker consumes it. See [OrderFilled](events/order_filled.md#fields).
- **Market order**. Order that seeks immediate execution at available prices.
  See [Market](orders/market.md).
- **Marketable limit order**. Limit order priced to match available liquidity immediately. A buy limit
  reaches or exceeds the best ask, and a sell limit reaches or falls below the best bid.
  See [Orders](orders/index.md#overview).
- **Open order**. Order with an unset emulation trigger and status `ACCEPTED`, `TRIGGERED`,
  `PARTIALLY_FILLED`, `PENDING_UPDATE`, or `PENDING_CANCEL`. Both pending statuses are also in flight
  and can apply before venue acknowledgment. See [Order state flow](orders/index.md#order-state-flow)
  and [Terminal reconciliation provenance](execution/policies.md#terminal-reconciliation-provenance).
- **Order**. Instruction to buy or sell an instrument under specified execution conditions.
  See [Orders](orders/index.md).
- **Order command**. Message requesting an action such as submitting, modifying, or canceling an order.
  See [Execution flow](execution/index.md#execution-flow).
- **Order event**. Message recording order initialization, a state change, a command outcome, or a fill
  correction. See [Order events](events/index.md#order-events-1).
- **Order management system (OMS) type** (`OmsType`). Setting that determines how orders map to positions,
  including netting and hedging. See [Order management system](execution/index.md#order-management-system-oms).
- **Position**. Exposure to an instrument over an open-close cycle, derived from fills assigned to a
  position ID. See [Positions](positions.md).
- **Reconciliation**. Alignment of Nautilus order and position state with venue reports.
  See [Execution Reconciliation](execution/reconciliation.md).
- **Unknown outcome**. A live command may have reached the venue and still lacks a definitive result.
  See [Command outcomes](execution/policies.md#command-outcomes).
- **Venue order ID** (`VenueOrderId`). Order identifier normally assigned by the trading venue.
  Nautilus can generate it locally for a synthetic reconciliation order.
  See [Order event fields](events/index.md#common-python-order-event-fields) and
  [Reconciliation invariants](execution/reconciliation.md#reconciliation-invariants).

[book-types]: order_book.md#book-types
[order-terminology]: orders/index.md#terminology
