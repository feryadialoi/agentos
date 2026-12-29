# Reading web pages

A tool with which a coding agent reads one page of the web, as Claude Code has with WebFetch. Asked by 兴来大人 on
2026-12-29: "langsung kerjakan yang masih kurang", where this was the first item of the list. This text is waiting
for review.

Until now the model used `curl` through the shell: a page came as raw HTML of which most is not text, and every
address was a new question for the person.

## Diagrams

What one call goes through:

```mermaid
flowchart TD
    call["Model: web_fetch https://docs.rs/x"] --> check{"http(s), no password,<br/>no secret, not an<br/>internal number?"}
    check -->|no| refused["Refused, no question"]
    check -->|yes| allowed{"Host allowed in<br/>this session?"}
    allowed -->|no| card["Card: once, always<br/>for this host, or no"]
    allowed -->|yes| resolve
    card -->|yes| resolve{"Does the name lead to<br/>a public address?"}
    resolve -->|no| refused2["Refused: internal host"]
    resolve -->|yes| get["Download, at most<br/>5 MB and 30 s"]
    get --> moved{"Redirect?"}
    moved -->|same host| check2["Same checks"] --> resolve
    moved -->|another host| back["The model gets the new<br/>address and has to ask"]
    moved -->|no| text["HTML to Markdown,<br/>40,000 characters at a time"]
```

## Requirements

### Reading

- R-001: `web_fetch` gets the page at `url`. HTML comes as Markdown without scripts, styles, menus and footers.
  Text and JSON come as they are. Anything else, such as a picture, is an error that names its type.
- R-002: One answer has at most 40,000 characters. A longer page says how much there is, and `start` gets the next
  part. A download ends at 5 MB, and a call after 30 seconds.
- R-003: An answer other than success is an error with its status.

### What it may reach

- R-004: Only `http` and `https`. An address with a user name, a password or a secret that AgentOS knows is refused.
- R-005: Hosts of this computer and its network are refused, also when a public name leads there. The addresses that
  are checked are the ones that are dialed.
  Why: a check of the name alone is passed by a name that points to `127.0.0.1`, or by one that changes in between.
- R-006: A redirect is followed on the same host, with the same checks. One to another host is given to the model.
  Why: a site that was allowed could otherwise send the agent, and what is in the address, anywhere.

### Permission

- R-007: It asks by default, also in plan mode, where it is not refused. "Always" covers the host for the session.
- R-008: Hooks know it as `WebFetch`, and `if` takes `WebFetch(domain:docs.rs)`.
- R-009: It is there for the coding profile only. The assistant, to whom several people talk, does not have it.

## Not included

- A search of the web. It needs a service with a key.
- Pages that need a sign-in, or a browser to show their text.
- Going through a proxy: it would resolve the name itself, past the check of R-005.
