# orderflow

Something happens to an order: an `Event`. Every module in `src/` does its own part with each event.
Amounts are whole cents.

## Refunds (not built yet)

The new event `Refunded { amount }` comes after `Paid`, for all or a part of the money. Its name in text
form is `refunded` and it carries its amount like `paid` does.

| Module | What it does with a refund |
|---|---|
| `audit` | `refund of 12.34` |
| `email` | sends a mail with the subject `Your refund of 12.34` |
| `ledger` | takes the amount out again |
| `metrics` | counts in `orders_refunded` |
| `status` | `Refunded` when everything was paid back, `PartlyRefunded` when less |
| `webhook` | `{"event":"refunded","amount":1234}` |
| `export` | a row `refunded;-12.34` |
| `permissions` | only a manager may do it |
| `replay` | reads `refunded 1234` |
| `timeline` | the icon `↩` |
| `stock` | nothing: goods come back with their own event |
