# tole-gateway

[![CI](https://github.com/ajianaz/tole-gateway/actions/workflows/ci.yml/badge.svg)](https://github.com/ajianaz/tole-gateway/actions/workflows/ci.yml)
[![License: Apache-2.0](https://img.shields.io/badge/License-Apache--2.0-blue.svg)](LICENSE)

A small chat gateway for [`tole serve`](https://github.com/codecoradev/tole).
A separate process and a thin client of the tole serve API: it links no
`tole-core` and holds no business logic. The first channel is Telegram (one
bot, long polling, no inbound port); Discord follows. Single user first.

**Status:** the Telegram path is implemented and tested against fakes: text
messages become tole turns, approvals come back as Allow and Deny buttons,
sessions roll over after four idle hours. It has not run against the real
Telegram service yet; see [docs/e2e.md](docs/e2e.md) for what is proven and what
is not. Roadmap: [docs/design.md](docs/design.md).

## How it works

```
Telegram  <--long polling-->  tole-gateway  <--HTTP, loopback-->  tole serve
```

- One chat is one tole session. A message becomes `POST /sessions/{id}/prompt`
  and the answer comes back to the chat.
- A prompt that needs permission stops with `approval_required`; the gateway
  shows the tool and a one-line description with **Allow** and **Deny**
  buttons. The decision goes through tole's single approval gate. An approval
  you do not answer is denied.
- Optionally (`[notify]`, off by default) tole's signed outbound webhooks tell
  the gateway about approvals raised by a resumed turn and about the end of
  that turn, so it need not poll for them; polling remains the slow fallback.
- A new session starts after 4 hours without a message from you, or on `/new`.
- Only chats on the allowlist, or one that has just entered the one-time
  pairing code, reach tole. Everyone else gets no reply at all.

## Quickstart

1. **Run tole serve** on the same machine (loopback only, with a token). Give
   it your LLM provider as usual (`TOLE_BASE_URL`, `TOLE_API_KEY`,
   `TOLE_MODEL`):

   ```bash
   umask 077 && openssl rand -hex 32 > ~/.config/tole-serve-token
   tole serve --bind 127.0.0.1 --port 7801 --token-file ~/.config/tole-serve-token
   ```

2. **Create a Telegram bot.** Talk to [@BotFather](https://t.me/BotFather),
   send `/newbot`, and keep the token it gives you.

3. **Write the gateway config** (every key is explained in
   [docs/config.md](docs/config.md)); start from the example:

   ```bash
   mkdir -p ~/.config/tole-gateway
   cp config.example.toml ~/.config/tole-gateway/config.toml
   ```

   Keep secrets out of the file: put the bot token in a file readable only by
   you, or in the environment.

   ```bash
   export TOLE_GATEWAY_BOT_TOKEN='123456:...'      # from BotFather
   export TOLE_SERVE_TOKEN="$(cat ~/.config/tole-serve-token)"
   ```

4. **Check, then run:**

   ```bash
   tole-gateway --config ~/.config/tole-gateway/config.toml --check
   tole-gateway --config ~/.config/tole-gateway/config.toml
   ```

5. **Authorize yourself.** Either list your Telegram user id in
   `auth.allowed_user_ids`, or leave the list empty: the gateway then prints a
   one-time pairing code on its console. Send that code to the bot in a private
   chat. Pairing lasts for this run only; the reply tells you the id to add to
   the config to keep access after a restart.

## Commands

| Command | What it does |
| --- | --- |
| `/new` | Start a fresh session (refused while a turn or an approval is pending). |
| `/cancel` | Stop the running turn, or deny a pending approval. |
| `/status` | Show whether the session is working or idle. |
| `/help` | List the commands. |

## Fallback + transparency

A message that names no one reaches the default (fallback) session, its reply
lands in the chat it came from, and the gateway's log names the profile the
message was routed to.

- The session profile resolves in this order: `tole.profile`, then
  `tole.default_profile`, then tole's own default profile.
- Every session open or resume writes exactly one INFO log line:
  `route: chat=<id> session=<id> state=new|resumed reason=first|idle|rollover|fallback fallback=<true|false> profile=<name|tole-default>`
  (`fallback` is true when `tole.profile` is unset).
- `tole-gateway --check` prints the effective default profile.

## Escalation suggestions (HITL)

The fallback session may propose a specialist, but nothing opens until you tap
Accept — no persona session, no persona tokens, no tool grants happen before
that tap, and dismissing is free.

- A proposal is the last line of a reply in the form
  `escalate: topic=<slug>; handles=<a,b>; rationale=<text>; preset=<name>; budget=<n>`
  (`topic` and at least one of `handles` / `preset` are required). The gateway
  renders it as one message with Accept / Dismiss buttons, showing the handles,
  the rationale, the preset and the budget estimate.
- Accept opens the specialist session under the preset's name (or the first
  handle when no preset applies) and the chat is told the session is open.
- Anti-nag: at most one open suggestion per conversation, and a dismissed topic
  is not proposed again in the same conversation.
- Presets are config data under `[escalation_presets.<name>]`
  (`handles`, `budget`): a suggestion can only name a configured preset, never
  one the model invents. `tole-gateway --check` lists them.

## Persona commands

Personas come from config files (tole user-config profiles plus the
gateway's `[gateway.mentions]` mapping); the chat commands only read and
select (issue #53, the owner's Telegram decision):

- `/persona list` — known mappings, with the chat's active persona marked
- `/persona use <name>` — the chat's plain messages route to that persona's
  durable session, no `@` needed; an unknown name gets the refusal notice
- `/persona reset` — back to the default routing
- `/persona show <name>` — which profile a handle resolves to
- `/discuss a,b question` — ONE discussion run with those personas; the
  Telegram-safe way to fold, where an `@` token can link a real username

The active persona is per chat and in-memory: a gateway restart returns
to the default routing. On Telegram the commands are registered with
`setMyCommands` at startup so they appear in the menu.

## Mention routing

A message that starts with `@handle` routes to that persona's own session
instead of the chat's fallback session (issue #41, tole#969 part 1):

- Resolution order: an explicit `[gateway.mentions]` entry
  (`handle = "profile-name"`) wins; otherwise the handle itself is the
  profile name (identity mapping — adding a profile to tole's config makes
  `@thatname` routable with no gateway change); when serve refuses the
  profile, the gateway falls back to the configured fallback profile and
  says so in the reply — an unknown handle never silently becomes a generic
  session.
- The persona session is durable: one session per (chat, handle), not
  subject to the 4-hour idle rollover, so the persona accumulates memory
  across mentions. If serve no longer knows the stored session, a fresh one
  is opened under the same handle.
- Approvals from a persona session surface in the same chat, through the
  existing approval flow.
- The route line carries `mention=<handle>` and `reason=mention` whenever a
  message routes by mention. `tole-gateway --check` lists the mentionable
  handles and the profiles they resolve to.
- A message mentioning several personas folds into ONE discussion run
  (`POST /discussions`, serve #1042): the resolved profiles form the
  participant set, the message without its handle tokens is the question,
  and `[gateway.discussion]` (`budget_tokens`, `max_rounds`) prices it. The
  run is polled and its outcome delivered in the same chat; a start failure
  is reported and never retried.

## Security model

- Allowlist or pairing only; messages from anyone else are dropped silently.
- Approvals go only through tole's gate. The gateway never approves on its own
  and has no code path that approves without your button press. Destructive
  tools cannot be approved from chat (tole refuses them over serve).
- Tokens and the pairing code never appear in logs, errors or chat messages.
  The pairing code is shown only on the console.
- Keep tole serve on loopback. It speaks plain HTTP; do not expose it, and do
  not run the gateway on a different host without a TLS-terminating proxy.
- Run one gateway process per state directory (the session index has no lock).

## Optional Laya prompt guard

The gateway can optionally pre-classify inbound prompts with a Laya `/v1/decide`
endpoint before forwarding them to `tole serve`. The guard is **OFF by default**:
unless `TOLE_GATEWAY_LAYA_URL` is set and non-empty, zero network calls are made
and forwarding is byte-identical.

| Environment variable | Default | Meaning |
| --- | --- | --- |
| `TOLE_GATEWAY_LAYA_URL` | unset (OFF) | Laya base URL (e.g. `https://laya.codecora.dev`); presence enables the guard |
| `TOLE_GATEWAY_LAYA_TOKEN` | unset | Optional Bearer token sent in `Authorization: Bearer <token>` |
| `TOLE_GATEWAY_LAYA_TIMEOUT_MS` | `3000` | Per-call HTTP timeout in milliseconds |
| `TOLE_GATEWAY_LAYA_INJECT_FLAG` | `0.7` | Injection noul score at or above which the prompt is flagged |
| `TOLE_GATEWAY_LAYA_INJECT_REJECT` | `0.9` | Injection noul score at or above which the prompt is rejected |

Verdicts (the first 4000 characters of the prompt are sent to Laya; allowed and
flagged prompts still forward the full original text):

- **Allow** (`injection < flag`): forwarded normally.
- **Flag** (`flag <= injection < reject`): forwarded normally with a `WARN` log
  carrying the injection score, route label, and SHA-256 of the first 64 characters
  of the prompt (never the raw prompt).
- **Reject** (`injection >= reject`): blocked before `tole serve` is called,
  answered in chat with a notice including the confidence score, and logged at
  `WARN` with the SHA-256 prefix hash.

**Fail-open:** timeouts, non-200 responses, and malformed payloads log one `WARN`
and forward the prompt as usual so the guard never takes the gateway down.

## Build

```bash
cargo build --workspace --release
./target/release/tole-gateway --version
```

## Documentation

- [docs/config.md](docs/config.md): every configuration key and environment variable.
- [docs/notify.md](docs/notify.md): the optional receiver for tole's signed webhooks.
- [docs/design.md](docs/design.md): decisions, module plan and roadmap.
- [docs/e2e.md](docs/e2e.md): end-to-end tests against a real `tole serve`.
- [CONTRIBUTING.md](CONTRIBUTING.md): workflow, branches, PRs, review gate.
- [docs/repo-settings.md](docs/repo-settings.md): owner checklist for repository settings.
- [SECURITY.md](SECURITY.md): how to report a vulnerability.

## License

Apache-2.0, see [LICENSE](LICENSE).
