# Test Kit

```{eval-rst}
.. automodule:: nautilus_trader.testkit
   :members:
```

## Test data and instruments

The `read_csv*` and `read_parquet*` methods on `TestDataProvider` require pandas, as does
`quotes_from_histdata_csv`. The Parquet readers also require a Parquet engine supported by pandas.

```{eval-rst}
.. automodule:: nautilus_trader.testkit.providers
   :members: TestDataProvider, TestInstrumentProvider
```

## Asynchronous tests

```{eval-rst}
.. automodule:: nautilus_trader.testkit.functions
   :members:
```
