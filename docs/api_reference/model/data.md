# Data

```{eval-rst}
.. automodule:: nautilus_trader.model
   :no-index:
   :show-inheritance:
   :members: AggregationSource, AggressorSide, Bar, BarAggregation, BarIntervalType, BarSpecification, BarType, CustomData, DataType, DefiData, FundingRateUpdate, GreeksConvention, GreeksData, IndexPriceUpdate, InstrumentClose, InstrumentCloseType, InstrumentStatus, MarketStatus, MarketStatusAction, MarkPriceUpdate, OptionChainLegSource, OptionChainReference, OptionChainSlice, OptionGreekValues, OptionGreeks, OptionSideFilter, OptionStrikeData, PortfolioGreeks, PriceType, QuoteTick, StrikeRange, TradeTick, YieldCurve, custom_data_backend_kind, register_custom_data_class
   :member-order: bysource
```

## Custom data classes

`register_custom_data_class` requires a `from_json(data)` class method that reconstructs an instance
from the decoded JSON object. The `@customdataclass` decorator supplies this method.

```{eval-rst}
.. automodule:: nautilus_trader.model.custom
   :members: customdataclass
```
