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

`query_catalog` requires PyArrow. The default `CatalogOutput.PANDAS` output also requires pandas.
Select `CatalogOutput.POLARS` to return a Polars DataFrame when Polars is installed.

```{eval-rst}
.. automodule:: nautilus_trader.persistence.catalog_to_df
   :members: CatalogOutput, query_catalog
```
