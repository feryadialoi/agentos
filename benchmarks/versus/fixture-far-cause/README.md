# till

Prices for a small shop, in whole cents.

- `units`: arithmetic on cents. Shares of an amount are rounded half away from zero.
- `pricing`: lines, discounts and tax.
- `shop`: orders, invoices and refunds. A refund is the same order with negative quantities, and an
  invoice and its refund always cancel out.
