---------------------------- MODULE permission_flow ----------------------------
(***************************************************************************)
(* The tool permission flow of one run, as the code on this branch does   *)
(* it. Sources:                                                            *)
(*   crates/agentos-server/src/broker.rs   request, decide, finish_request *)
(*   crates/agentos-server/src/persist.rs  permission_requests rows,      *)
(*                                         recover_interrupted             *)
(*   crates/agentos-server/src/gateway.rs  send_permission_notices,       *)
(*                                         component_click_reply,          *)
(*                                         may_decide_permission           *)
(*   crates/agentos-runtime/src/executor.rs approval raced against cancel  *)
(*                                                                         *)
(* In memory (lost on a crash): the broker's pending map with each        *)
(* request's single-use oneshot sender, the waiter's receiver and the      *)
(* session grant cache. Durable (kept): the permission_requests row. See   *)
(* README.md for what is abstracted away.                                  *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS Req,      \* the permission requests of the run, e.g. {1, 2}
          Users,    \* "requester", "operator", "other"
          ResidualRace
            \* TRUE: the waiter may give up between decide's is_closed()
            \* check and its send, as the code allows. FALSE: that window is
            \* assumed away, to show what the check alone closes.

Kinds == {"allow_once", "allow_session", "deny"}

(* gateway.rs may_decide_permission: the principal is "operator", or the  *)
(* clicker is the user whose turn asked. The card records the requester.  *)
MayDecide(u) == u \in {"requester", "operator"}

StateText(k) == CASE k = "allow_once"    -> "allowed_once"
                  [] k = "allow_session" -> "allowed_session"
                  [] k = "deny"          -> "denied"

VARIABLES
  up,         \* the process is running (FALSE after a crash: the restart
              \* marks the run failed, nothing of it resumes)
  cancelled,  \* the run's cancellation token (turn cancelled, or a graceful
              \* shutdown, which cancels every run)
  ask,        \* per request: "idle" | "waiting" | "resolved" | "finished"
              \*   | "bycache" (allowed by a session grant, no row) | "dead"
  inPending,  \* the request's grip is in the broker's pending map
  chan,       \* the grip's oneshot sender is still unclaimed
  rx,         \* the waiter's receiver is alive (its select has not finished)
  mailbox,    \* a decision sent into the oneshot: "empty" | "allow" | "deny"
  timer,      \* the broker timeout fired for the request
  outcome,    \* what the waiter's select returned
  durable,    \* permission_requests.state, "none" before the row exists
  grant,      \* the session cache holds the grant key (both requests carry
              \* the same tool and input, so they share one key)
  card,       \* "none" | "shown" | "failed" (the outbox never delivered it)
  dpc,        \* the request's in-flight decide: "idle" | "claimed" (sender
              \*   taken, not yet checked) | "checked" (is_closed() was
              \*   false; an allow_session grant is written) | "sent" |
              \*   "sendfail"
  dkind,      \* the decision that in-flight decide carries
  duser,      \* who made it
  executed,   \* "no" | "decision" | "grant": how the tool came to run
  \* history variables, only read by the properties
  sends,      \* decisions delivered to the waiter
  decidedBy,  \* who made the delivered decision
  allowSent,  \* an allow decision was delivered to this request's waiter
  grantBy,    \* requests whose allow_session decision was delivered
  seedFailed, \* requests whose allow_session seeded the grant, then found
              \* the waiter gone ("nothing was decided")
  grantSource \* per request run by a grant: the decisions that grant came from

vars == <<up, cancelled, ask, inPending, chan, rx, mailbox, timer, outcome,
          durable, grant, card, dpc, dkind, duser, executed,
          sends, decidedBy, allowSent, grantBy, seedFailed, grantSource>>

\* Variables that only AskByGrant and DecideSend change.
ghosts == <<seedFailed, grantSource>>

TypeOK ==
  /\ up \in BOOLEAN /\ cancelled \in BOOLEAN /\ grant \in BOOLEAN
  /\ ask \in [Req -> {"idle", "waiting", "resolved", "finished", "bycache", "dead"}]
  /\ inPending \in [Req -> BOOLEAN] /\ chan \in [Req -> BOOLEAN]
  /\ rx \in [Req -> BOOLEAN] /\ timer \in [Req -> BOOLEAN]
  /\ mailbox \in [Req -> {"empty", "allow", "deny"}]
  /\ outcome \in [Req -> {"none", "allow", "deny", "timeout", "cancelled"}]
  /\ durable \in [Req -> {"none", "pending", "allowed_once", "allowed_session",
                          "denied", "timeout", "cancelled"}]
  /\ card \in [Req -> {"none", "shown", "failed"}]
  /\ dpc \in [Req -> {"idle", "claimed", "checked", "sent", "sendfail"}]
  /\ dkind \in [Req -> Kinds \cup {"none"}]
  /\ duser \in [Req -> Users \cup {"none"}]
  /\ executed \in [Req -> {"no", "decision", "grant"}]
  /\ sends \in [Req -> Nat] /\ decidedBy \in [Req -> Users \cup {"none"}]
  /\ allowSent \in [Req -> BOOLEAN] /\ grantBy \subseteq Req
  /\ seedFailed \subseteq Req /\ grantSource \in [Req -> SUBSET Req]

Init ==
  /\ up = TRUE /\ cancelled = FALSE /\ grant = FALSE
  /\ ask = [r \in Req |-> "idle"]
  /\ inPending = [r \in Req |-> FALSE] /\ chan = [r \in Req |-> FALSE]
  /\ rx = [r \in Req |-> FALSE] /\ mailbox = [r \in Req |-> "empty"]
  /\ timer = [r \in Req |-> FALSE] /\ outcome = [r \in Req |-> "none"]
  /\ durable = [r \in Req |-> "none"] /\ card = [r \in Req |-> "none"]
  /\ dpc = [r \in Req |-> "idle"] /\ dkind = [r \in Req |-> "none"]
  /\ duser = [r \in Req |-> "none"] /\ executed = [r \in Req |-> "no"]
  /\ sends = [r \in Req |-> 0] /\ decidedBy = [r \in Req |-> "none"]
  /\ allowSent = [r \in Req |-> FALSE] /\ grantBy = {}
  /\ seedFailed = {} /\ grantSource = [r \in Req |-> {}]

(***************************************************************************)
(* The run asks (ScopedApproval::request_approval). Code Mode asks can be *)
(* pending together, so the two requests ask in any order.                *)
(***************************************************************************)

\* A session grant answers before anything becomes pending.
AskByGrant(r) ==
  /\ up /\ ~cancelled /\ ask[r] = "idle" /\ grant
  /\ ask' = [ask EXCEPT ![r] = "bycache"]
  /\ executed' = [executed EXCEPT ![r] = "grant"]
  /\ grantSource' = [grantSource EXCEPT ![r] =
       grantBy \cup {q \in Req : dpc[q] \in {"checked", "sendfail"}
                                 /\ dkind[q] = "allow_session"}]
  /\ UNCHANGED <<up, cancelled, inPending, chan, rx, mailbox, timer, outcome,
                 durable, grant, card, dpc, dkind, duser,
                 sends, decidedBy, allowSent, grantBy, seedFailed>>

\* broker.request: the grip goes into the pending map before the row and
\* the event exist, then the row is inserted as pending.
Ask(r) ==
  /\ up /\ ~cancelled /\ ask[r] = "idle" /\ ~grant
  /\ ask' = [ask EXCEPT ![r] = "waiting"]
  /\ inPending' = [inPending EXCEPT ![r] = TRUE]
  /\ chan' = [chan EXCEPT ![r] = TRUE]
  /\ rx' = [rx EXCEPT ![r] = TRUE]
  /\ durable' = [durable EXCEPT ![r] = "pending"]
  /\ UNCHANGED <<up, cancelled, mailbox, timer, outcome, grant, card,
                 dpc, dkind, duser, executed, sends, decidedBy, allowSent, grantBy>>

\* The gateway mints the card's tokens and queues the card. The outbox may
\* never deliver it (enqueue error, or the row goes dead).
Card(r) ==
  /\ up /\ ask[r] \in {"waiting", "resolved", "finished"} /\ card[r] = "none"
  /\ \E shown \in {"shown", "failed"} : card' = [card EXCEPT ![r] = shown]
  /\ UNCHANGED <<up, cancelled, ask, inPending, chan, rx, mailbox, timer,
                 outcome, durable, grant, dpc, dkind, duser, executed,
                 sends, decidedBy, allowSent, grantBy>>

TimeoutFires(r) ==
  /\ up /\ ask[r] = "waiting" /\ ~timer[r]
  /\ timer' = [timer EXCEPT ![r] = TRUE]
  /\ UNCHANGED <<up, cancelled, ask, inPending, chan, rx, mailbox, outcome,
                 durable, grant, card, dpc, dkind, duser, executed,
                 sends, decidedBy, allowSent, grantBy>>

\* The waiter's select over the oneshot, the timeout and the ask's cancel
\* token (a child of the run's). tokio::select! picks any ready branch.
Resolve(r) ==
  /\ up /\ ask[r] = "waiting"
  /\ ResidualRace \/ dpc[r] # "checked"
  /\ \E o \in {"allow", "deny", "timeout", "cancelled"} :
       /\ \/ o \in {"allow", "deny"} /\ mailbox[r] = o
          \/ o = "timeout" /\ timer[r]
          \/ o = "cancelled" /\ cancelled
       /\ outcome' = [outcome EXCEPT ![r] = o]
  /\ rx' = [rx EXCEPT ![r] = FALSE]
  /\ ask' = [ask EXCEPT ![r] = "resolved"]
  /\ UNCHANGED <<up, cancelled, inPending, chan, mailbox, timer, durable,
                 grant, card, dpc, dkind, duser, executed,
                 sends, decidedBy, allowSent, grantBy>>

\* broker.finish_request: only timeout and cancelled are written here (decide
\* writes client decisions); the row changes only while it is pending.
Finish(r) ==
  /\ up /\ ask[r] = "resolved"
  /\ durable' = [durable EXCEPT ![r] =
       IF outcome[r] \in {"timeout", "cancelled"} /\ @ = "pending"
       THEN outcome[r] ELSE @]
  /\ inPending' = [inPending EXCEPT ![r] = FALSE]
  /\ ask' = [ask EXCEPT ![r] = "finished"]
  /\ UNCHANGED <<up, cancelled, chan, rx, mailbox, timer, outcome, grant, card,
                 dpc, dkind, duser, executed, sends, decidedBy,
                 allowSent, grantBy>>

\* executor.rs: the approval is raced against cancellation with the cancel
\* branch first; the tool runs only on an allow seen while not cancelled.
Execute(r) ==
  /\ up /\ ~cancelled /\ ask[r] = "finished" /\ outcome[r] = "allow"
  /\ executed[r] = "no"
  /\ executed' = [executed EXCEPT ![r] = "decision"]
  /\ UNCHANGED <<up, cancelled, ask, inPending, chan, rx, mailbox, timer,
                 outcome, durable, grant, card, dpc, dkind, duser,
                 sends, decidedBy, allowSent, grantBy>>

(***************************************************************************)
(* Decisions. A click passes the binding check and may_decide_permission  *)
(* before its token is consumed (a refused click leaves the card live),   *)
(* and only a click on a delivered card exists. The operator may also     *)
(* decide through the HTTP API, which needs no card. broker.decide then   *)
(* claims the single-use sender. Without it (decided already, or the grip *)
(* is gone, as after a timeout, a cancel or a restart) decide only replays *)
(* the durable row and changes nothing, so such a click, a late one or a   *)
(* second delivery of the same one, is a stuttering step and not written  *)
(* out. After the claim, decide checks sender.is_closed(): if the waiter  *)
(* already gave up it replays and writes no grant. Otherwise an           *)
(* allow_session grant lands before the send ("the grant lands before the *)
(* run wakes"), and the send can still fail if the waiter gave up after   *)
(* the check (the residual race, see ResidualRace).                       *)
(***************************************************************************)

Claim(r, k, u) ==
  /\ up /\ inPending[r] /\ chan[r] /\ dpc[r] = "idle"
  /\ chan' = [chan EXCEPT ![r] = FALSE]
  /\ dpc' = [dpc EXCEPT ![r] = "claimed"]
  /\ dkind' = [dkind EXCEPT ![r] = k]
  /\ duser' = [duser EXCEPT ![r] = u]
  /\ UNCHANGED <<up, cancelled, ask, inPending, rx, mailbox, timer, outcome,
                 durable, grant, card, executed, sends, decidedBy, allowSent,
                 grantBy>>

\* sender.is_closed(), then seed_session_cache for an allow_session.
DecideCheck(r) ==
  /\ up /\ dpc[r] = "claimed"
  /\ IF rx[r]
     THEN /\ dpc' = [dpc EXCEPT ![r] = "checked"]
          /\ grant' = (grant \/ dkind[r] = "allow_session")
          /\ UNCHANGED <<dkind, duser>>
     ELSE /\ dpc' = [dpc EXCEPT ![r] = "idle"]
          /\ dkind' = [dkind EXCEPT ![r] = "none"]
          /\ duser' = [duser EXCEPT ![r] = "none"]
          /\ UNCHANGED grant
  /\ UNCHANGED <<up, cancelled, ask, inPending, chan, rx, mailbox, timer,
                 outcome, durable, card, executed, sends, decidedBy, allowSent,
                 grantBy>>

Click(u, r, k) == MayDecide(u) /\ card[r] = "shown" /\ Claim(r, k, u)

ApiDecide(r, k) == Claim(r, k, "operator")

DecideSend(r) ==
  /\ up /\ dpc[r] = "checked"
  /\ IF rx[r]
     THEN LET allow == dkind[r] # "deny" IN
          /\ mailbox' = [mailbox EXCEPT ![r] = IF allow THEN "allow" ELSE "deny"]
          /\ dpc' = [dpc EXCEPT ![r] = "sent"]
          /\ sends' = [sends EXCEPT ![r] = @ + 1]
          /\ decidedBy' = [decidedBy EXCEPT ![r] = duser[r]]
          /\ allowSent' = [allowSent EXCEPT ![r] = @ \/ allow]
          /\ grantBy' = IF dkind[r] = "allow_session" THEN grantBy \cup {r}
                        ELSE grantBy
          /\ UNCHANGED seedFailed
     \* The waiter resolved first (timeout or cancel): nothing was decided.
     ELSE /\ dpc' = [dpc EXCEPT ![r] = "sendfail"]
          /\ seedFailed' = IF dkind[r] = "allow_session" THEN seedFailed \cup {r}
                           ELSE seedFailed
          /\ UNCHANGED <<mailbox, sends, decidedBy, allowSent, grantBy>>
  /\ UNCHANGED <<up, cancelled, ask, inPending, chan, rx, timer, outcome,
                 durable, grant, card, dkind, duser, executed, grantSource>>

\* "Nothing was decided, so nothing may stay granted", then replay.
DecideUnseed(r) ==
  /\ up /\ dpc[r] = "sendfail"
  /\ grant' = IF dkind[r] = "allow_session" THEN FALSE ELSE grant
  /\ dpc' = [dpc EXCEPT ![r] = "idle"]
  /\ dkind' = [dkind EXCEPT ![r] = "none"]
  /\ duser' = [duser EXCEPT ![r] = "none"]
  /\ UNCHANGED <<up, cancelled, ask, inPending, chan, rx, mailbox, timer,
                 outcome, durable, card, executed,
                 sends, decidedBy, allowSent, grantBy>>

\* resolve_permission_request (UPDATE ... WHERE state = 'pending'), then the
\* grip leaves the pending map.
DecideWrite(r) ==
  /\ up /\ dpc[r] = "sent"
  /\ durable' = [durable EXCEPT ![r] =
       IF @ = "pending" THEN StateText(dkind[r]) ELSE @]
  /\ inPending' = [inPending EXCEPT ![r] = FALSE]
  /\ dpc' = [dpc EXCEPT ![r] = "idle"]
  /\ dkind' = [dkind EXCEPT ![r] = "none"]
  /\ duser' = [duser EXCEPT ![r] = "none"]
  /\ UNCHANGED <<up, cancelled, ask, chan, rx, mailbox, timer, outcome,
                 grant, card, executed, sends, decidedBy, allowSent, grantBy>>

(***************************************************************************)
(* Environment.                                                           *)
(***************************************************************************)

\* The turn is cancelled, or the process shuts down gracefully (it cancels
\* every run and waits for them).
Cancel ==
  /\ up /\ ~cancelled
  /\ cancelled' = TRUE
  /\ UNCHANGED <<up, ask, inPending, chan, rx, mailbox, timer, outcome,
                 durable, grant, card, dpc, dkind, duser, executed,
                 sends, decidedBy, allowSent, grantBy>>

\* The process dies and starts again. Memory is gone. On the restart
\* recover_interrupted fails the run and sets every pending
\* permission_requests row to cancelled; other rows stay as they were. The
\* run never resumes. A late click finds no token (the registry is in
\* memory) and an API decision finds no grip: both only replay the row.
Crash ==
  /\ up
  /\ up' = FALSE
  /\ ask' = [r \in Req |-> IF ask[r] \in {"waiting", "resolved"} THEN "dead"
                           ELSE ask[r]]
  /\ inPending' = [r \in Req |-> FALSE]
  /\ chan' = [r \in Req |-> FALSE]
  /\ rx' = [r \in Req |-> FALSE]
  /\ mailbox' = [r \in Req |-> "empty"]
  /\ grant' = FALSE
  /\ dpc' = [r \in Req |-> "idle"]
  /\ dkind' = [r \in Req |-> "none"]
  /\ duser' = [r \in Req |-> "none"]
  /\ durable' = [r \in Req |-> IF durable[r] = "pending" THEN "cancelled"
                               ELSE durable[r]]
  /\ UNCHANGED <<cancelled, timer, outcome, card, executed,
                 sends, decidedBy, allowSent, grantBy>>

Settled(r) == ask[r] \in {"finished", "bycache", "dead"}

\* Where a run legitimately stops: after a crash, or once every request
\* settled (or was never asked because the run was cancelled first) and no
\* decision is in flight.
Terminal ==
  \/ ~up
  \/ \A r \in Req : (Settled(r) \/ (ask[r] = "idle" /\ cancelled))
                    /\ dpc[r] = "idle"

Done == Terminal /\ UNCHANGED vars

\* An action that leaves the history of grants alone.
Q(A) == A /\ UNCHANGED ghosts

Next ==
  \/ \E r \in Req :
       \/ AskByGrant(r) \/ DecideSend(r)
       \/ Q(Ask(r)) \/ Q(Card(r)) \/ Q(TimeoutFires(r))
       \/ Q(Resolve(r)) \/ Q(Finish(r)) \/ Q(Execute(r))
       \/ Q(DecideCheck(r)) \/ Q(DecideUnseed(r)) \/ Q(DecideWrite(r))
       \/ \E k \in Kinds : Q(ApiDecide(r, k)) \/ \E u \in Users : Q(Click(u, r, k))
  \/ Q(Cancel) \/ Q(Crash)
  \/ Done

\* The process's own steps are fair, and so is the timer. Clicks, cancels,
\* crashes and the card's fate are not: nobody has to click.
Fairness ==
  \A r \in Req :
    /\ WF_vars(Q(TimeoutFires(r))) /\ WF_vars(Q(Resolve(r)))
    /\ WF_vars(Q(Finish(r))) /\ WF_vars(Q(DecideCheck(r)))
    /\ WF_vars(DecideSend(r))
    /\ WF_vars(Q(DecideUnseed(r))) /\ WF_vars(Q(DecideWrite(r)))

Spec == Init /\ [][Next]_vars /\ Fairness

(***************************************************************************)
(* Properties.                                                            *)
(***************************************************************************)

\* Each request is decided at most once.
DecidedAtMostOnce == \A r \in Req : sends[r] <= 1

\* Only the requester or an operator decides.
OnlyRequesterOrOperator ==
  \A r \in Req : decidedBy[r] \in {"none", "requester", "operator"}

\* A tool runs only on an allow delivered for that request, or on a session
\* grant whose allow_session decision was not withdrawn. (The grant lands
\* before the decision is delivered, by design; decide withdraws it when
\* the delivery fails, because then "nothing was decided".)
NoExecutionWithoutDecision ==
  \A r \in Req : executed[r] = "decision" => allowSent[r]

NoExecutionOnWithdrawnGrant ==
  \A r \in Req : executed[r] = "grant" => grantSource[r] \ seedFailed # {}

NoExecutionWithoutAllow == NoExecutionWithoutDecision /\ NoExecutionOnWithdrawnGrant

\* After the request timed out or was cancelled, or the process crashed,
\* nothing (a late or repeated click included) makes it execute.
NoExecutionAfterTimeoutCancelOrCrash ==
  [][\A r \in Req :
       (outcome[r] \in {"timeout", "cancelled"} \/ ~up)
         => executed'[r] = executed[r]]_vars

\* A decided row never changes again.
DecidedRowIsFinal ==
  [][\A r \in Req :
       durable[r] \notin {"none", "pending"} => durable'[r] = durable[r]]_vars

\* Every request the run asked eventually settles (the run never waits
\* forever, also when its card was never delivered).
EveryAskSettles == \A r \in Req : (ask[r] # "idle") ~> Settled(r)

\* Every pending row eventually records an outcome.
EveryRowResolves ==
  \A r \in Req : (durable[r] = "pending") ~> (durable[r] # "pending")

=============================================================================
