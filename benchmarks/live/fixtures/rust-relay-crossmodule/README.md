# relay

Message relay: tokens are verified, envelopes routed, and failed
deliveries parked. Standard library only.

## Routing chain (contract)

For one accepted envelope, the processing chain is exactly:

`ingest::accept` → `auth::verify` → `queue::route` → `dlq::park` (only
when routing fails) — `journal::append` runs first, before verify.

Downstream integrators rely on the order of side effects; do not
reorder without a routing review.
