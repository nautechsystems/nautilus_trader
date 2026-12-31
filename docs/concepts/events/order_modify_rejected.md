# OrderModifyRejected

`OrderModifyRejected` records that a `ModifyOrder` command was rejected. The `ExecutionEngine`
applies it to the order, updates the `Cache`, and publishes it on the `MessageBus`. A trading venue or
simulated matching engine can reject the request. Local refusals before sending produce
[`OrderModifyDenied`](order_modify_denied.md).

Typical transition: `PENDING_UPDATE` -> previous status (for example `ACCEPTED`). Handler:
`on_order_modify_rejected`.

- **Deferred fills on last pending upsize**: If fills already reached or exceeded the confirmed
  quantity while an upsize was pending, a venue rejection (`reconciliation=False`) of the last
  pending upsize closes the order as `FILLED` (including from `PENDING_CANCEL`). A local timeout
  rejection (`reconciliation=True`) keeps the order open for later venue evidence.
- **Working states**: In `SUBMITTED`, `ACCEPTED`, `TRIGGERED`, and `PARTIALLY_FILLED`, a rejection
  preserves the order's status and terms, including any amendments already applied by
  `OrderUpdated`.
- **Pending cancellation**: In `PENDING_CANCEL`, a rejection preserves the pending cancellation
  unless the deferred-fill rule above closes the order.

## Fields

Beyond the [common Python order event fields](index.md#common-python-order-event-fields),
`OrderModifyRejected` carries:

| Field            | Python type              | Required/default | Description                                      |
| ---------------- | ------------------------ | ---------------- | ------------------------------------------------ |
| `reason`         | `str`                    | Required         | The order update rejection reason.               |
| `venue_order_id` | `VenueOrderId` or `None` | `None`           | The venue-assigned order identifier, if known.   |
| `account_id`     | `AccountId` or `None`    | `None`           | The account associated with the order, if known. |
| `reconciliation` | `bool`                   | Required         | If generated during reconciliation.              |

## Example

Reading the event in a strategy handler:

```python
def on_order_modify_rejected(self, event: OrderModifyRejected) -> None:
    self.log.warning(
        f"Modify rejected for {event.client_order_id}: {event.reason}",
    )
```

## Related guides

- [Events](index.md) - Event categories, dispatch, and the common order event fields.
- [Orders](../orders/) - Order types and the state machine.
