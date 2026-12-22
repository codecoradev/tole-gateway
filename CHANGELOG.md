# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project uses `0.x` versions until the owner decides otherwise.

## [Unreleased]

### Added
- Escalation suggestions (issue #39, tole #977 part 2): a fallback-session reply may propose a specialist with `escalate: topic=..; handles=..; rationale=..; preset=..; budget=..`; the gateway shows it as one message with Accept / Dismiss buttons and nothing opens or spends a token before Accept. Accept opens the specialist session under the preset's name (or the first handle); dismissal clears and logs it. Anti-nag: one open suggestion per conversation and a dismissed topic is not re-proposed there. Presets are config data (`[escalation_presets.<name>]`, `handles`, `budget`) and are listed by `--check`.
- The default (fallback) profile and routing transparency lines (issue #37, tole #977 part 1): `tole.default_profile` names the profile a session opens under when `tole.profile` is unset (unset: tole's own default profile). Every session open or resume logs one INFO line, `route: chat=.. session=.. state=new|resumed reason=first|idle|rollover|fallback fallback=.. profile=..`, naming the profile the message was routed to. `--check` prints the effective default profile.
- The Discord adapter, slice 1 (issue #32; the epic's second channel): a thin gateway-websocket client (identify, heartbeat, reconnect with resume and backoff) plus the REST text flow — DM messages from allowlisted or paired users become prompts, replies split on the 2000-character limit, typing indicator included. Selected with `channel = "discord"` and configured under `[discord]` (`TOLE_GATEWAY_DISCORD_TOKEN`). Tested against fakes only.
- The Discord adapter, slice 2 (issue #32): approvals on Discord. A prompt is one message with Approve/Deny buttons whose custom ids are the app's button data; a press arrives as an interaction, is acknowledged at once with a type-6 callback over REST (Discord has no callback-answer on the gateway socket), and reaches the app as a button press like on Telegram. The outcome replaces the prompt text and strips the buttons through a message edit; a press on a button nobody remembers is ignored, never an error. Cron results need no Discord code: they travel the same `send_text` leg as every reply. Tested against fakes only.

### Changed
- The message splitter and credential resolution are shared by both adapters (#35): the top-level `render` module holds the splitter and the single-message truncation, parameterized by the platform limit (Telegram 4096, Discord 2000 UTF-16 units), and one helper resolves the bot token for either channel. No behavior change.

### Fixed
- Decisions follow tole's first-decision-only route (tole #938). A `409` answer (the request was already decided the other way, or had expired) is reported as "already approved/denied/expired" instead of "could not record", and no denial is queued for it. An Allow whose answer was lost is retried once, which lets tole finish the audit and start the resume; before, the gateway watched a session that never resumed.

### Added
- CI job `E2E (real tole)` (`.github/workflows/e2e.yml`) runs the `#[ignore]` e2e tests against a real `tole serve` built with `cargo install --git ... --rev <pinned SHA> --locked` (tole has no release with `turn_finished` yet). Not a required check at first; see `docs/e2e.md`.
- End-to-end tests of the webhook path against a real `tole serve` with a `[webhook_out]` destination pointing at the gateway's receiver (`tests/e2e.rs`, `webhook_*`, run with `TOLE_BIN`): an approval raised after an Allow and the `turn_finished` end of the wait arrive by event without polling, forged and stale deliveries are dropped with a bare `401`, and polling still completes with the receiver off or without `turn_finished`. The fake provider can now ask for a second write (`WRITE a.md ALSO b.md`).
- After an Allow, a verified `turn_finished` past the pre-decision log position ends the wait: one log read for a completed turn, the next approval for a parked one, a fixed gateway-written line for a cancelled, failed or blocked one. With the receiver on, the status, log and approval polls run only every `fallback_poll_secs` as the fallback for a lost event; with it off nothing changes.

  **Upgrade note:** if you run with `[notify] enabled = true` and tole's `[webhook_out.<name>] events` list does not include `turn_finished`, answers after an Allow become slower: each one waits for the fallback poll, up to `fallback_poll_secs` (default 15 s) instead of about 1 s. Add `turn_finished` to that list (it needs a tole with #962), or lower `fallback_poll_secs`.
- The webhook receiver accepts tole's `turn_finished` event (tole #962): verified with the same v2 signature, window and dedupe, capped at 2 KiB, its id checked against the session and `last_seq` it names, and the latest turn end of each session recorded by `(last_seq, at, settle)` (the settle counter alone is not trusted across a tole restart). Pinned against tole's second signing vector.
- Optional receiver for tole's signed outbound webhooks (`[notify]`, off by default, loopback unless told otherwise; see `docs/notify.md`). It verifies the v2 HMAC over the raw body in constant time, a 300 second timestamp window and the headers against the body, dedupes on the delivery id (tole retries at least once), caps the body, answers every refusal with the same bare `401`, and keeps the key as a `Secret` taken from the environment or a 0600 file. An approval raised by a resumed turn now reaches the chat without polling for it; polling stays as a slow fallback and when the receiver is off.
- Telegram gateway: the dispatcher that turns chat messages into tole turns, shows approvals as Allow and Deny buttons, waits for the resumed turn after an allow, denies approvals that nobody answers, and handles `/new`, `/cancel`, `/status` and `/help` with one turn at a time per chat.
- `tole serve` HTTP client with typed errors and the Telegram Bot API adapter (long polling, safe plain-text rendering, message splitting).
- Allowlist and one-time console pairing, the chat-to-session index with the four-hour idle rollover, and bounded one-shot approval buttons.
- Configuration file with environment overrides for secrets, validation that reports every problem at once, and `--config` / `--check` on the command line.
- Repository bootstrap: Cargo workspace with the `tole-gateway` binary skeleton (`--version`, `--help`), CI and governance workflows, commit-msg hook, contributor docs and the design document with the G1 to G5 roadmap.
