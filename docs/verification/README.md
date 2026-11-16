# Verification: the tool permission flow in TLA+

`permission_flow.tla` models how one run asks for tool permission, how a
person decides on Discord or through the API, and what timeouts,
cancellation and a crash do to it. It follows the code as it is, not an
ideal design:

| Code | Modeled as |
| --- | --- |
| `broker.rs` `request` | `Ask`: the grip (single-use oneshot sender) enters the pending map, then the row is inserted as `pending` |
| `broker.rs` select over decision, timeout, cancel | `Resolve`: any ready branch may win, as with `tokio::select!` |
| `broker.rs` `finish_request` | `Finish`: writes `timeout` or `cancelled` (only while `pending`), drops the grip |
| `broker.rs` `decide` | `Claim` (take the sender), `DecideCheck` (`sender.is_closed()`: if the waiter gave up, replay), `DecideSend` (one step: for `allow_session`, insert the grant, send, and take the grant out again if the send failed, all under the `session_cache` lock; a failed send replays), `DecideWrite` (`UPDATE ... WHERE state = 'pending'`, drop the grip) |
| `ScopedApproval::request_approval`, `has_grant` | `AskByGrant`: a session grant answers before anything is pending; `has_grant` reads under the same lock as `DecideSend` |
| `gateway.rs` `send_permission_notices` | `Card`: the card is delivered, or never is (enqueue error, dead row) |
| `gateway.rs` click handler, `may_decide_permission` | `Click(u, r, k)`: only on a delivered card, only the requester or an operator |
| HTTP decision endpoint | `ApiDecide`: the operator, no card needed |
| `executor.rs` approval raced against cancel (cancel first) | `Execute`: the tool runs only on an allow seen while the run is not cancelled |
| Turn cancel, graceful shutdown | `Cancel` |
| Crash and restart, `recover_interrupted` | `Crash`: every in-memory structure is lost, `pending` rows become `cancelled`, other rows stay, the run never resumes |

Durable state (`durable`, the `permission_requests.state` column) is kept
apart from in-memory state (`inPending`, `chan`, `rx`, `mailbox`, `grant`),
as in the code. Constants: two requests of one run, which carry the same
tool and input and so share one session grant key; users `requester`,
`operator` and `other`. The waiter can still give up between the
`is_closed()` check and the send (`Resolve` may run between `DecideCheck`
and `DecideSend`); the send then fails inside the locked section and no
other request can see the grant.

The durable grant row (`insert_permission_grant`, written only after a
successful send) is not a separate variable. A crash between the send and
that write loses the grant, but the restart fails the run, so this run
never asks again; no step is needed for it. A grant that does reach the
store matters only to later runs of the session, which the model does not
contain.

## Abstracted away

- Confirmation tokens. A card has three single-use tokens, so a second
  click (another button, another person, or the same click delivered
  twice) still reaches `decide`; what makes the first decision win is the
  single-use sender. A click that cannot claim the sender only replays the
  durable row and changes nothing, so the model treats it as a stuttering
  step. Token expiry, the surface check and the binding table are left
  out; `other` stands for every user `may_decide_permission` refuses.
- Cards minted before requesters were recorded (decidable by any bound
  user).
- Events, audit rows, metrics, the `waiting_permission` status overlay and
  the replies a refused or replayed click gets.
- `finish_execution` (cancels still-pending grips at terminal stamping) and
  `clear_session`.
- Time. The timeout is a flag that may fire at any moment while a request
  waits; the timer step is fair.
- The tool itself (its own timeout, its result). "Executed" means the
  executor started it.
- Ordering of outer tool calls. Outer approvals are sequential; Code Mode
  asks may be pending together. The model lets the two requests ask in any
  order, so it covers both.

## Running TLC

Java 11 or later and `tla2tools.jar` from
<https://github.com/tlaplus/tlaplus/releases> (kept outside the repo):

```sh
TLA2TOOLS=/path/to/tla2tools.jar scripts/check-permission-model.sh
```

which runs `permission_flow_safety.cfg`, `permission_flow_settles.cfg` and
`permission_flow_rows.cfg`, each as

```sh
cd docs/verification
java -XX:+UseParallelGC -cp "$TLA2TOOLS" tlc2.TLC -workers auto \
  -config permission_flow_safety.cfg permission_flow.tla
```

`permission_flow.cfg` checks everything in one run; pass its name to the
script to use it.

CI runs it in `.github/workflows/verification.yml`, a workflow of its own so
the normal CI never waits for it. It starts on pull requests and pushes to
main that change `docs/verification/`, `scripts/check-permission-model.sh` or
`crates/agentos-server/src/broker.rs`, uses the runner's JDK, downloads
`tla2tools.jar` v1.7.4 with a pinned SHA-256 (checked on every run, cached
between runs) and fails unless all three configurations report no error. To
move to another TLA+ release, change `TLA_VERSION` and `TLA_SHA256` together.
The three configurations took 2 min 5 s in total with v1.7.4 on a 10-core
laptop (Temurin 21), one after another.

## Properties and results

TLC2 Version 2026.11.15.002146 (rev: bc1b506), 10 workers on a 10-core
Apple laptop.

| Property | Kind | Result |
| --- | --- | --- |
| `DecidedAtMostOnce`: each request is decided at most once | invariant | holds |
| `OnlyRequesterOrOperator`: only the requester or an operator decides | invariant | holds |
| `NoExecutionWithoutDecision`: a tool runs on its own request only after an allow was delivered for that request | invariant | holds |
| `NoExecutionOnWithdrawnGrant`: a tool run on a session grant has a delivered `allow_session` decision behind it | invariant | holds |
| `NoExecutionAfterTimeoutCancelOrCrash`: after a timeout, a cancel or a crash, no later step (a late or repeated click included) runs the tool | action property | holds |
| `DecidedRowIsFinal`: a decided row never changes again | action property | holds |
| no deadlock other than the terminal states (`Done` stutters only in `Terminal`) | deadlock check | holds |
| `EveryAskSettles`: under fairness every request the run asked settles, also when its card was never delivered | liveness | holds |
| `EveryRowResolves`: every `pending` row eventually records an outcome | liveness | holds |

| Configuration | Checks | Result |
| --- | --- | --- |
| `permission_flow_safety.cfg` | invariants, action properties, deadlock | no error, 5 s |
| `permission_flow_settles.cfg` | `EveryAskSettles` | no error, 47 s |
| `permission_flow_rows.cfg` | `EveryRowResolves` | no error, 45 s |
| `permission_flow.cfg` | all of the above in one run | no error, 1 min 12 s |

Every run explores the same graph: 3,026,498 states generated, 689,948
distinct, depth 23. Liveness checking takes most of the time, so the
default run splits the two liveness properties into their own
configurations to keep each under a minute. Shrinking the constants did
not help: without `operator` in `Users` the operator still decides through
the API and the graph has the same 689,948 distinct states.

## Found by the model, fixed

- **A request could run on an "Always allow" grant whose decision never
  landed** (fixed in d600318 and cc88596). `decide` wrote the grant before
  sending the decision and took it back only after the send failed, so
  another request could find it meanwhile. d600318 added a
  `sender.is_closed()` check after the claim; TLC still found the window
  between that check and the send (the waiter times out after the check,
  the grant is written, the send fails, request 2 runs on the grant).
  cc88596 inserts the grant, sends and removes the grant on failure under
  the `session_cache` lock that `has_grant` reads under, and stores the
  grant durably only after a successful send. `NoExecutionOnWithdrawnGrant`
  now holds.
- **A crash left pending permission rows pending forever** (fixed in
  d600318). `recover_interrupted` failed the run but did not touch
  `permission_requests`. A restart now sets every `pending` row to
  `cancelled`, and `EveryRowResolves` holds.
