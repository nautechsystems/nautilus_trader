# Persistence

```{eval-rst}
.. automodule:: nautilus_trader.persistence
   :show-inheritance:
   :inherited-members:
   :members:
   :member-order: bysource
```

## File loaders

The loaders require pandas. Reading Parquet files also requires a Parquet engine supported by pandas.

```{eval-rst}
.. automodule:: nautilus_trader.persistence.loaders
   :members:
```

## Catalog query conversion

`query_catalog` requires PyArrow. Select `CatalogOutput.ARROW` to return a PyArrow table.
The default `CatalogOutput.PANDAS` returns a pandas DataFrame and requires pandas.
`CatalogOutput.POLARS` returns a Polars DataFrame and requires Polars.

```{eval-rst}
.. automodule:: nautilus_trader.persistence.catalog_to_df
   :members: CatalogOutput, query_catalog
```
