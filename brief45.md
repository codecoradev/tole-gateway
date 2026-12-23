# Mission: mention routing slice B — multi-mention folds into ONE discussion run (tole-gateway #45, tole#969 amendment + tole#977)

You are working in the tole-gateway repo on branch `feat/mention-fold-45`.
Work ONLY on what this brief lists.

## Premise (measured, verified on 2026-12-22)

- Serve exposes discussions (#1042): `POST /discussions` (keys: `question`,
  `criteria`, `participants`, `budget_tokens`, `max_rounds`, `files`, `id`),
  `POST /discussions/estimate`, `GET /discussions`, `GET /discussions/{id}`,
  `POST /discussions/{id}/resume`, `POST /discussions/{id}/stop`.
  Participants are profile names from the OWNER's user config.
- Gateway slice A (#41, merged): a leading `@handle` routes to one persona
  session (src/mentions.rs parse -> resolve; ensure_persona). Only the FIRST
  token is parsed today — a message with several handles mentions several
  personas, which tole#977 (owner amendment 2026-11-19) folds into ONE
  discussion run with that participant set.
- The gateway's tole client (src/tole_client.rs) speaks sessions only — it
  has no discussions methods yet.

## Scope (slice B)

1. **tole_client.rs**: add discussions calls — `start_discussion(question,
   participants, budget_tokens, max_rounds)` (POST /discussions),
   `estimate_discussion(...)` (POST /discussions/estimate),
   `discussion(id)` (GET /discussions/{id}). Keep the client's existing
   error mapping and auth. Minimal, no extra abstractions.
2. **Mention parse** (src/mentions.rs): `parse_all(text)` — every
   `@handle` token in the message (still name-rule-valid), each resolved
   through the existing order (explicit > identity). A message with exactly
   one handle keeps today's path unchanged. A message with two or more
   handles folds.
3. **Fold** (src/app.rs): two-or-more handles -> start ONE discussion run:
   participants = the resolved profile names in first-mention order,
   question = the message text (handles stripped is fine, keep it simple),
   budget_tokens + max_rounds from new config. Say one line first that the
   discussion started (with the participant list), then deliver the result
   when it finishes. Serve-side start failure is reported in the chat, no
   silent retry storm: one attempt, then the error.
4. **Config** (src/config.rs): `[gateway.discussion]` with `budget_tokens`
   and `max_rounds` (both optional, validated positive when present).
   Documented in config.example.toml + docs/config.md.
5. **Route line**: a folded message logs the kept format with
   `reason=mention` and `mention=a,b` (all handles, comma-separated); the
   profile field carries the first participant. No other route changes.
6. **Docs**: README mention-routing section gains the fold paragraph;
   docs/design.md Sessions rows; CHANGELOG entry referencing #45.

Out of scope: discussion resume/stop UI, per-round progress messages,
discussion criteria/files config, any tole-core change.

## Work order

1. tole_client.rs discussions calls + unit tests of the request bodies
   (fake tole has a generic router — add a discussions route to it or a
   dedicated fake section; keep auth tests intact).
2. parse_all + unit tests (zero, one, two, three handles, invalid mixed
   in).
3. Config + validation + docs.
4. app.rs fold + route line + integration tests (see acceptance).
5. Docs. `cargo fmt --all && cargo clippy --workspace --all-targets -- -D
   warnings && cargo test --workspace` after EVERY step.

## Acceptance (the verify script checks these)

- `cargo fmt --all -- --check`; clippy `-D warnings`; `cargo test
  --workspace` 0 failures (baseline 332 + yours).
- A message with two handles produces exactly ONE POST /discussions whose
  participants carry both resolved profiles in order (integration test).
- A message with one handle produces zero POST /discussions (single
  path unchanged) (integration test).
- The fold reply names the participants; a start failure is reported and
  no discussion is retried (integration test with a fail_once/fail route
  on POST /discussions).
- README/design/CHANGELOG/config.example.toml/docs/config.md all mention
  the fold; route line carries `mention=a,b`.

## Rules

- Do NOT push, do NOT create PRs, do NOT run `gh pr` write commands.
- Keep the slice-A behavior untouched: single-mention tests must keep
  passing with their names and assertions intact.
- Loop guard: the same test failing 3 times after real changes — stop and
  report the diff in your summary.
