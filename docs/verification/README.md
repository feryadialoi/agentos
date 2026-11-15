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
| `broker.rs` `decide` | `Claim` (take the sender), `DecideCheck` (`sender.is_closed()`: if the waiter gave up, replay and write no grant; otherwise an `allow_session` grant lands here), `DecideSend` (into the oneshot, or fails because the waiter gave up after the check), `DecideUnseed` (withdraw the grant after a failed send), `DecideWrite` (`UPDATE ... WHERE state = 'pending'`, drop the grip) |
| `ScopedApproval::request_approval` | `AskByGrant`: a session grant answers before anything is pending |
| `gateway.rs` `send_permission_notices` | `Card`: the card is delivered, or never is (enqueue error, dead row) |
| `gateway.rs` click handler, `may_decide_permission` | `Click(u, r, k)`: only on a delivered card, only the requester or an operator |
| HTTP decision endpoint | `ApiDecide`: the operator, no card needed |
| `executor.rs` approval raced against cancel (cancel first) | `Execute`: the tool runs only on an allow seen while the run is not cancelled |
| Turn cancel, graceful shutdown | `Cancel` |
| Crash and restart, `recover_interrupted` | `Crash`: every in-memory structure is lost, `pending` rows become `cancelled`, other rows stay, the run never resumes |

Durable state (`durable`, the `permission_requests.state` column) is kept
apart from in-memory state (`inPending`, `chan`, `rx`, `mailbox`, `grant`),
as in the code. Constants: two requests of one run, which carry the same
tool and input and so share one session grant key; `ResidualRace`, which
says whether the waiter may give up between `decide`'s `is_closed()` check
and its send. The code allows that, so the residual race is modeled as an
explicit window (`DecideCheck` and `DecideSend` are separate steps and
`Resolve` may run between them), not abstracted away. `ResidualRace = FALSE`
closes the window only to show what the check alone achieves. Users `requester`,
`operator` and `other`.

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

which runs, for each configuration,

```sh
cd docs/verification
java -XX:+UseParallelGC -cp "$TLA2TOOLS" tlc2.TLC -workers auto \
  -config permission_flow.cfg permission_flow.tla
```

It is not part of CI.

## Properties and results

TLC2 Version 2026.11.15.002146 (rev: bc1b506), 10 workers on a 10-core
Apple laptop.

| Property | Kind | Result |
| --- | --- | --- |
| `DecidedAtMostOnce`: each request is decided at most once | invariant | holds |
| `OnlyRequesterOrOperator`: only the requester or an operator decides | invariant | holds |
| `NoExecutionWithoutDecision`: a tool runs on its own request only after an allow was delivered for that request | invariant | holds |
| `NoExecutionOnWithdrawnGrant`: a tool run on a session grant has a grant decision behind it that was not withdrawn | invariant | **violated** through the residual race; holds without it |
| `NoExecutionAfterTimeoutCancelOrCrash`: after a timeout, a cancel or a crash, no later step (a late or repeated click included) runs the tool | action property | holds |
| `DecidedRowIsFinal`: a decided row never changes again | action property | holds |
| no deadlock other than the terminal states (`Done` stutters only in `Terminal`) | deadlock check | holds |
| `EveryAskSettles`: under fairness every request the run asked settles, also when its card was never delivered | liveness | holds |
| `EveryRowResolves`: every `pending` row eventually records an outcome | liveness | holds |

| Configuration | Checks | Result |
| --- | --- | --- |
| `permission_flow.cfg` | every property, residual race on | `NoExecutionWithoutAllow` violated (open finding below), 14,955 states generated, 4,802 distinct, depth 9, 1 s |
| `permission_flow_without_grant_race.cfg` | every property except `NoExecutionOnWithdrawnGrant`, residual race on | no error: 3,922,606 states generated, 808,260 distinct, depth 23, 1 min 33 s |
| `permission_flow_no_residual_race.cfg` | every property, residual race off | no error: 2,335,998 states generated, 552,340 distinct, depth 23, 54 s |

## Open finding: the residual race after the `is_closed()` check

Trace (`permission_flow.cfg`):

1. Request 1 asks; its timeout fires.
2. The operator decides `allow_session` through the API: `decide` claims
   the sender (`Claim`).
3. `sender.is_closed()` is false, the waiter is still there, so the grant
   is written (`DecideCheck`).
4. The waiter's select now takes the timeout branch and drops its
   receiver (`Resolve(1)`, outcome `timeout`).
5. The send fails; `decide` will withdraw the grant (`DecideSend` fails).
6. Before it does, request 2 asks for the same tool and input, finds the
   grant and runs the tool (`AskByGrant(2)`).

Code: `crates/agentos-server/src/broker.rs`, `PermissionBroker::decide`,
between the `is_closed()` check and `sender.send`, with
`seed_session_cache` (an `.await`) in between;
`ScopedApproval::request_approval` reads the cache without coordinating
with an in-flight `decide`. The window is much narrower than before the
check, but it is still there. With the window assumed away
(`permission_flow_no_residual_race.cfg`) every property holds.

## Found by the model, fixed in d600318

- **An "Always allow" on a request whose waiter had already given up**
  seeded the session grant and withdrew it only after the send failed, so
  another request could run on it meanwhile. `decide` now checks
  `sender.is_closed()` after the claim and writes no grant when the waiter
  is gone. The window that remains is the open finding above.
- **A crash left pending permission rows pending forever**:
  `recover_interrupted` failed the run but did not touch
  `permission_requests`. A restart now sets every `pending` row to
  `cancelled`, and `EveryRowResolves` holds.
