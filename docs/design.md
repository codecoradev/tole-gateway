# tole-gateway design

Status: the Telegram path (G2 and G3) is implemented and tested against fakes;
not yet run against the real Telegram service. The Discord adapter (issue #32,
slices 1 and 2: text flow, approval buttons and the interaction path) is
implemented against fakes. This file records decisions and
the roadmap; update it in the same PR that changes either.

## 1. What it is

A small chat gateway for [`tole serve`](https://github.com/codecoradev/tole), the
HTTP/SSE face of the tole agent harness. It is a **separate process and a thin
client of the tole serve API**: it links no `tole-core` and holds no business
logic. Sessions, tools, approvals, budgets and storage stay in tole.

- First channel: Telegram (one bot, long polling, so no inbound port).
- Second channel: Discord.
- The channel seam (a trait) is extracted only once two adapters exist, not
  before.
- Single user first.

## 2. Decisions

### Authorization

- A chat is authorized by a config allowlist of Telegram user ids.
- First contact from an unknown user uses a one-time pairing code printed on
  the server console. The code is single-use, expires, and is never logged
  anywhere else.
- Messages from any other chat are dropped without a reply.

### Approvals

- A pending approval is shown as inline buttons with the tool and the one-line
  redacted description from tole. The approval row carries no risk field: over
  serve only Write-tier tools can be queued, so the message says so.
- An unanswered approval is a denial.
- Destructive tools are never approvable from chat. tole enforces this; the
  gateway offers no way around it.
- When a prompt stops for an approval, tole serve answers
  `stopReason: approval_required` with the approval row
  ([codecoradev/tole#571](https://github.com/codecoradev/tole/issues/571)).
  The gateway renders that row.

### Sessions

- One chat = one tole session, with one profile per chat.
- Session profile (the fallback chain, #37): a chat binding (none exists yet)
  → `tole.profile` → `tole.default_profile` → tole's own default profile.
- Every session open or resume logs one transparency line at INFO:
  `route: chat=X session=Y state=new|resumed reason=first|idle|rollover|fallback
  fallback=true|false profile=<name|tole-default>`.
- Escalation suggestions (tole#977 part 2, #39): the fallback session may end
  a reply with `escalate: topic=..; handles=..; rationale=..; preset=..;
  budget=..`. The gateway renders it as Accept / Dismiss buttons — nothing
  opens and no persona token is spent before Accept (HITL); Accept opens the
  specialist session under the preset's name (or the first handle), dismissal
  clears and logs. Anti-nag: one open suggestion per conversation and a
  dismissed topic is not re-proposed there.
- Presets are config data (`[escalation_presets.<name>]`: `handles`,
  `budget`); a suggestion can only name a configured preset. The doctor lists
  them.
- Mention routing (tole#969 part 1, #41): a message starting with `@handle`
  routes to that persona's session. Resolution: explicit `[gateway.mentions]`
  entry > identity mapping (the handle names the profile) > the fallback
  profile with a notice in the reply — never a silent generic session.
- A persona session is one durable session per (chat, handle), exempt from
  the 4-hour idle rollover; a serve-side rejection of its id opens a fresh
  one under the same handle. Its approvals surface in the origin chat.
- A message mentioning two or more personas folds into ONE discussion run
  (serve #1042, the tole #977 amendment): participants = the resolved
  profiles in first-mention order, question = the handle-stripped message,
  priced by `[gateway.discussion]`; one attempt, the outcome delivered in
  the origin chat; a single mention keeps its persona session (issue #45).
- A new session starts after **4 hours without a message from the owner**, or
  on `/new`.
  - Only the owner's messages count toward the idle time.
  - A running turn or a pending approval blocks the rollover.
- Older sessions stay in tole's append-only logs. The gateway keeps its own
  chat-to-session index.

### Notifications and cron results

- Cron results and approval notifications arrive through tole's outbound
  signed webhook delivery target (design in the tole repository,
  `docs/webhook-delivery-design.md`, issue
  [codecoradev/tole#911](https://github.com/codecoradev/tole/issues/911)). The
  gateway therefore holds no SSE stream per session; the server caps streams at
  8.
- The receiver (`[notify]`, [notify.md](notify.md)) is optional and off by
  default. With it on, the wait after an allow is event-driven: an
  `approval_requested` event shows an approval raised by the resumed turn, and
  a `turn_finished` past the pre-decision log position ends the wait with one
  read of the new log entries (the event is a pointer, not the answer). Events
  are hints (tole queues them in memory for 15 minutes and loses them on a
  restart), so the approvals, `GET /sessions/{id}/status` and log polls stay as
  a slow fallback every `fallback_poll_secs`. With the receiver off, polling is
  as before. `cron_run_finished` is acknowledged and ignored; presenting cron
  results, and polling `GET /cron/runs`, are not implemented yet.
- Incoming deliveries are verified (signature and freshness) before anything
  is shown.

### Secrets

Bot tokens, signing secrets, API keys and pairing codes never appear in
arguments, logs, error messages or tool output.

## 3. Crate layering and module plan

One binary crate (`crates/tole-gateway`) for now. Planned modules, added only
when the roadmap step that needs them lands:

| Module | Role |
|--------|------|
| `config` | Load and validate configuration (allowlist, profiles, tole URL and credentials). |
| `tole_client` | HTTP/SSE client for the tole serve API. No tole-core types. |
| `auth` | Allowlist check and one-time pairing. |
| `sessions` | Chat-to-session index and the 4-hour rollover rule. |
| `approvals` | Render approval rows as buttons; map answers to allow or deny; timeouts are denials. |
| `escalation` | Parse `escalate:` proposals, resolve against config presets with the anti-nag state (one open suggestion per conversation, dismissed topics remembered), render the suggestion and its Accept / Dismiss buttons (#39). |
| `telegram` | Telegram adapter (long polling, rendering, buttons). |
| `notify` | Optional webhook receiver (verify, dedupe, hub of announced approvals and turn ends); polling stays as the fallback. |
| `render` | Message splitter and single-message truncation shared by both adapters, parameterized by the platform limit (Telegram 4096, Discord 2000 UTF-16 units; 20 parts) (#35). |

When the Discord adapter arrives, the common adapter trait is extracted from
the two concrete adapters and the workspace may split into a library crate plus
the binary.

## 4. Roadmap

| Step | Scope | State |
|------|-------|-------|
| G1 | Repository bootstrap: workspace skeleton, CI and governance checks, docs. | done |
| G2 | Telegram adapter: long polling, allowlist and pairing, one chat = one session, `/new`, 4-hour rollover. | implemented, tested against fakes; live Telegram check pending |
| G3 | Approvals from chat: inline buttons, denial on timeout, polling fallback. | implemented, tested against fakes |
| G4 | Cron results and notifications through the signed webhook delivery target; second channel (Discord) and the adapter seam extraction. | webhook receiver for approval and `turn_finished` events implemented, tested against fakes and against a real `tole serve` with a `[webhook_out]` destination ([e2e.md](e2e.md)); cron results reach every channel through the generic `ChatPort::send_text` leg (no per-channel code); Discord adapter slices 1 and 2 implemented against fakes (#32): gateway-ws text flow, approval buttons, interactions acknowledged with a type-6 callback, message edits for the outcome; the seam extraction planned |
| G5 | Web dashboard. | later |

## Known limitations

- Events of one `getUpdates` batch run on separate tasks, so the order in which
  messages of one chat are handled is not guaranteed (for example `/new`
  followed by a prompt). Serializing per chat would block `/cancel` behind a
  running turn, so it is not done. The per-chat busy gate keeps this safe (one
  turn at a time, a pending approval blocks new work); only strict ordering is
  lost.
- tole acts only on the first decision of an approval (tole #938). If it marks
  an approval approved but fails to write its audit record, it answers 500 and
  starts no resume; the gateway reads the approval back, sends the same Allow
  once more (which finishes the audit and starts the resume) and then watches
  the session. This needs a tole that has #938; against an older tole a repeated
  Allow would resume twice.
- The per-chat busy flag is a plain boolean, not a counter. A button press that
  lands in the instant a prompt is being shown can clear the flag a moment
  early; the pending-approval check still blocks new work, and tole refuses a
  second turn on a busy session.
- Approval rows carry no risk field and only Write-tier tools can be queued over
  serve, so the message says so instead of showing a tier.
