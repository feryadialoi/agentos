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
| `broker.rs` `decide` | `Claim` (take the sender; an `allow_session` grant lands here), `DecideSend` (into the oneshot, or fails because the waiter is gone), `DecideUnseed` (withdraw the grant after a failed send), `DecideWrite` (`UPDATE ... WHERE state = 'pending'`, drop the grip) |
| `ScopedApproval::request_approval` | `AskByGrant`: a session grant answers before anything is pending |
| `gateway.rs` `send_permission_notices` | `Card`: the card is delivered, or never is (enqueue error, dead row) |
| `gateway.rs` click handler, `may_decide_permission` | `Click(u, r, k)`: only on a delivered card, only the requester or an operator |
| HTTP decision endpoint | `ApiDecide`: the operator, no card needed |
| `executor.rs` approval raced against cancel (cancel first) | `Execute`: the tool runs only on an allow seen while the run is not cancelled |
| Turn cancel, graceful shutdown | `Cancel` |
| Crash and restart, `recover_interrupted` | `Crash`: every in-memory structure is lost, rows stay, the run never resumes |

Durable state (`durable`, the `permission_requests.state` column) is kept
apart from in-memory state (`inPending`, `chan`, `rx`, `mailbox`, `grant`),
as in the code. Constants: two requests of one run, which carry the same
tool and input and so share one session grant key; users `requester`,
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
| `NoExecutionOnWithdrawnGrant`: a tool run on a session grant has a grant decision behind it that was not withdrawn | invariant | **violated**, finding 1 |
| `NoExecutionAfterTimeoutCancelOrCrash`: after a timeout, a cancel or a crash, no later step (a late or repeated click included) runs the tool | action property | holds |
| `DecidedRowIsFinal`: a decided row never changes again | action property | holds |
| no deadlock other than the terminal states (`Done` stutters only in `Terminal`) | deadlock check | holds |
| `EveryAskSettles`: under fairness every request the run asked settles, also when its card was never delivered | liveness | holds |
| `EveryRowResolves`: every `pending` row eventually records an outcome | liveness | **violated**, finding 2 |

| Configuration | Checks | Result |
| --- | --- | --- |
| `permission_flow.cfg` | every property above except `EveryRowResolves` | `NoExecutionWithoutAllow` violated after about 3,000 to 5,000 states, 1 s |
| `permission_flow_without_grant_race.cfg` | the same without `NoExecutionOnWithdrawnGrant` | no error: 2,766,590 states generated, 652,452 distinct, depth 21, 43 s |
| `permission_flow_rows.cfg` | `EveryRowResolves` | violated, 3 s |

## Findings

### 1. A request can run on an "Always allow" grant that decide then withdraws

Trace (`permission_flow.cfg`):

1. Request 1 asks (`Ask(1)`); its card is delivered.
2. Its timeout fires and the waiter's select returns `timeout`; the waiter
   has not yet run `finish_request`, so the grip is still in the pending
   map.
3. The operator (or the requester, by click) decides `allow_session`:
   `decide` claims the sender and seeds the session grant.
4. The send fails because the waiter is gone, so `decide` treats it as
   "nothing was decided" and will withdraw the grant.
5. Before it does, request 2 asks for the same tool and input, finds the
   grant, and runs the tool.

Code: `crates/agentos-server/src/broker.rs`, `PermissionBroker::decide`
seeds the grant (`seed_session_cache`) before `sender.send` and removes it
only after the send fails; `ScopedApproval::request_approval` reads the
cache with no coordination with an in-flight `decide`. The window is
short, but request 2 needs no click: a Code Mode ask, or the next tool call
once request 1 has returned, can hit it. Request 1's row then says
`timeout` and the clicker is told the request expired, while request 2
ran on that click.

### 2. A crash leaves pending permission rows pending forever

Trace (`permission_flow_rows.cfg`): request 1 asks (row `pending`), then
the process crashes before any outcome is written. After the restart
`recover_interrupted` marks the run `failed` but does not touch
`permission_requests`, and nothing else writes the row again. No tool runs
(the run is over, the grip and tokens are gone), but the permission list
shows a pending request for a failed run until retention prunes it, and a
late API decision answers `permission_expired` with state `pending`.

Code: `crates/agentos-server/src/persist.rs`,
`ExecutionStore::recover_interrupted`.
