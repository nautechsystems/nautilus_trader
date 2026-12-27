# Lighter

```{eval-rst}
.. automodule:: nautilus_trader.adapters.lighter
   :show-inheritance:
   :inherited-members:
   :members:
   :member-order: bysource
```

## Execution credentials

`LighterExecutionClientConfig` accepts registered ECDSA and Schnorr API keys on Lighter Core and
Robinhood Chain. Select the `deployment` and `environment` where you registered the account and key.
See [account and API key setup](https://nautilustrader.io/docs/nightly/integrations/lighter/#account-and-api-key-setup)
for slot selection and migration from Schnorr, and
[ECDSA verification](https://nautilustrader.io/docs/nightly/integrations/lighter/#ecdsa-verification)
for startup validation.

## Constants

```{eval-rst}
.. autodata:: nautilus_trader.adapters.lighter.LIGHTER

.. autodata:: nautilus_trader.adapters.lighter.LIGHTER_CLIENT_ID

.. autodata:: nautilus_trader.adapters.lighter.LIGHTER_ROBINHOOD

.. autodata:: nautilus_trader.adapters.lighter.LIGHTER_ROBINHOOD_CLIENT_ID

.. autodata:: nautilus_trader.adapters.lighter.LIGHTER_ROBINHOOD_VENUE

.. autodata:: nautilus_trader.adapters.lighter.LIGHTER_VENUE
```
