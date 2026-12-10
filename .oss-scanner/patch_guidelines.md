# How we would like patches made

## Size and scope of a fix

- Fix the root cause where the input is first parsed or checked, usually an extractor in
  `syncserver/src/web/extractors/` or `syncserver/src/tokenserver/extractors.rs`, rather than in
  each handler. Name similar issues elsewhere in the report instead of fixing them.
- A change to a `Db` trait or to its behavior goes into every backend (Spanner, MySQL, Postgres)
  in the same patch.
- Return an error the protocol already defines (`docs/src/syncstorage/api-1.5.md`,
  `docs/src/tokenserver/tokenserver-api.md`) and reuse an existing error variant. Never panic on
  request data. A new error variant needs the same `is_sentry_event` and `metric_label` handling
  as its neighbours in `syncserver/src/error.rs` and `syncserver/src/web/error.rs`.
- Keep the API, response formats and token format unchanged; Firefox clients depend on them. If
  the fix cannot, say so.
- Never edit an existing migration or `syncstorage-spanner/src/schema.ddl`. Add a new forward
  migration and a separate rollback.
- No new dependencies unless unavoidable; say so if so.
- One root cause per patch.

## Code style

- Follow the surrounding code and reuse its helpers and terms. Stable Rust at the workspace
  `rust-version`.
- Fix lints by changing code, not with `#[allow]`.
- Default to no new comment; at most one line where the code cannot speak for itself. Keep
  existing comments.
- Format with `cargo fmt`. Clippy must pass for every backend; `bash .oss-scanner/ci.sh` covers
  MySQL and Spanner.
- Never log, or put in a metric tag, a secret, a token or a raw fxa uid. Use the hashed uid.

## Tests

- Add a regression test that fails without the fix and passes with it, next to the existing tests
  for that code: unit tests in the same module, HTTP-level tests in `syncserver/src/server/test.rs`
  or `tools/integration_tests/`.
- Deterministic, and no network.

## Branch and commit message

- Against `master`. Conventional Commits subject, for example
  `fix(syncserver): reject batch ids from another collection`, plus at most one short body
  sentence. No exploit details.
