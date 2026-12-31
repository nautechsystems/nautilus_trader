# OrderPendingUpdate

`OrderPendingUpdate` records that the system has sent a `ModifyOrder` request to the trading venue
and awaits acknowledgement. The `ExecutionEngine` applies it to the order, updates the `Cache`,
and publishes it on the `MessageBus`.

Typical transition: `ACCEPTED` -> `PENDING_UPDATE`. Handler: `on_order_pending_update`.

When `quantity` exceeds the order's confirmed quantity, applied fills that reach or cross the
confirmed quantity keep the order open until the pending upsize resolves. Overfill checks allow
fills up to the highest pending requested total quantity. Cancellation, expiry, or terminal
reconciliation can still close the order.

## Fields

Beyond the [common Python order event fields](index.md#common-python-order-event-fields),
`OrderPendingUpdate` carries:

| Field            | Python type              | Required/default | Description                                                          |
| ---------------- | ------------------------ | ---------------- | -------------------------------------------------------------------- |
| `venue_order_id` | `VenueOrderId` or `None` | `None`           | The venue-assigned order identifier, if known.                       |
| `account_id`     | `AccountId` or `None`    | Required         | The account associated with the order, if known.                     |
| `quantity`       | `Quantity` or `None`     | `None`           | The requested total quantity when the modification changes quantity. |
| `reconciliation` | `bool`                   | Required         | If generated during reconciliation.                                  |

## Example

Reading the event in a strategy handler:

```python
def on_order_pending_update(self, event: OrderPendingUpdate) -> None:
    self.log.info(f"Modify pending for {event.client_order_id}")
```

## Related guides

- [Events](index.md) - Event categories, dispatch, and the common order event fields.
- [Orders](../orders/) - Order types and the state machine.
