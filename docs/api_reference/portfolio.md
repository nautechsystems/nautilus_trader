# Portfolio

The Python Portfolio exposes read-only account, PnL, exposure, margin, equity, and snapshot queries.
Use `register_statistic`, `deregister_statistic`, and `deregister_statistics` to manage the statistics
available through `statistics()`.

Instrument PnL and exposure queries accept fresh price overrides where applicable, and all eight
scalar and collection PnL and exposure queries accept an optional target currency. Conversion
failure returns no value for scalar methods and `net_exposures`, while PnL collection methods
raise. No method returns a partial mixed-currency total. The authoritative update and lifecycle
commands remain internal to the Rust engine.

```{eval-rst}
.. automodule:: nautilus_trader.portfolio
   :members:
```
