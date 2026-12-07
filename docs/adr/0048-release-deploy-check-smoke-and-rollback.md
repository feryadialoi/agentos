# ADR 0048: Release deploy check, smoke test and rollback

Date: 2026-11-15
Status: Accepted

Implemented in PR #29 (`06d0935`, `896173a`), PR #30 and PR #31 (`09442a1`,
`f08c21f`, `4324807`). The script is `deploy/release-deploy.sh`, called by the
`deploy` job of `.github/workflows/release.yml`.

## Context

The deploy job pulled images and started them. A release that started but did
not work (wrong version, restart loop, bots not connected, bot that cannot
answer) stayed up until someone noticed.

## Decision

`deploy/release-deploy.sh <tag> [previous-sha]` runs these steps:

1. Record the running images and whether every Discord bot is connected
   (`expect_bots`). Bots that were already down are not this release's fault,
   so they are required afterwards only if they were up before.
2. Run `agentos smoke` against the running release to learn whether it passes
   there (`smoke_before`).
3. Snapshot the databases with the running version (`agentos backup run`, ADR
   0045). A failed snapshot warns and the deploy goes on, because stopping
   would also stop the release that fixes the snapshot.
4. Pull and start the new images, waiting for healthy containers.
5. Check twice with a 30 s pause: the server reports the released version, its
   container did not restart, and (when expected) every bot is connected with
   no fatal close code. The check polls up to 180 s. A restart is not waited out.
6. Smoke test last, because it needs a model: `agentos smoke` makes the main bot
   ping the first extra bot in the notify channel and waits for its reply (ADR
   0043). Exit codes: 0 answered, 1 no answer, 2 not configured. Update
   2026-12-07: the ping goes in a reused "Deploy checks" thread under the notify
   channel, so two pings per deploy do not fill the channel.
7. Any failed step starts the previous images again, from the previous checkout
   for its compose file, and fails the job. Images are pruned only after a good
   deploy, so the previous one is still there.

**Smoke rule.** A failed smoke test rolls back only if it passed on the
previous release. A failure is retried once before it counts, because one slow
model answer must not undo a good release. With no earlier pass (it failed, or
the old image has no smoke command, or no notify channel) a failure is only a
warning, since a rollback would not fix quota or channel problems.

**Bot status is read by shape.** `bots_json` matches objects with the exact keys
`applicationId`, `connected`, `fatalCloseCode`, not the list named `bots`.

## Incident: v0.1.14 rolled back by a wrong check

The v0.1.14 deploy (run 43722487135) was rolled back although the release was
healthy: containers healthy, version correct, four bots started. Cause: the
gateway health answer had gained a second list named `bots` (token usage per
bot, under `budgets`). The script's `sed` took the last one, empty on a day
without usage, and reported `bots: none reported`. The rollback itself worked:
v0.1.13 was running again about 4 minutes after the deploy began. Fix (PR #30):
match the status objects by shape; the test's fake health answer now carries
both lists in the server's key order.

## Alternatives rejected

- **Roll back on any smoke failure.** Rejected: a model quota problem would
  roll back a good release and not fix anything.
- **No retry on the smoke test.** Rejected in `4324807`: one slow answer must
  not undo a release. The fake docker covers a smoke run that fails once and
  then answers (no rollback) and one that fails twice (rollback).

## Consequences

- The script is tested against a fake docker in `deploy/tests/release-deploy.test.sh`,
  run by the CI lint job (about 10 s).
- The deploy of the release that introduced the smoke command (v0.1.16)
  skipped the smoke test before the deploy, because the running v0.1.15 had no
  such command. After the deploy it ran in the real notify channel and passed.
- The script has run on the real VPS: it deployed v0.1.15 and v0.1.16 and rolled
  back v0.1.14.
- If the rollback does not come up, the script says the server needs a person.
