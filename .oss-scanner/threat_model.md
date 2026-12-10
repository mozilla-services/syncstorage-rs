# Threat model

## What this project does and where untrusted input enters

syncstorage-rs is the Firefox Sync server. It has two parts, both served by one actix-web binary,
`syncserver`:

- the storage service, which holds each user's synced bookmarks, history, passwords, tabs and so
  on as Basic Storage Objects (BSOs) grouped into collections;
- Tokenserver, which trades a Mozilla accounts (FxA) OAuth token for short-lived storage
  credentials and assigns the user to a storage node.

Mozilla runs it for every Firefox Sync user. Others self-host it
(`docs/src/how-to/how-to-run-sync-server.md`). Production uses the Spanner storage backend and a
MySQL Tokenserver database. The MySQL and Postgres storage backends are for self-hosters.

Firefox encrypts sync data on the client with keys the server never sees
(`docs/src/sync-client/overview.md`). The server stores opaque payloads. So a cross-user read
exposes ciphertext and metadata (collection names, record ids, counts, sizes, timestamps), while a
cross-user write or delete can destroy someone's data. Integrity and availability of other users'
data matter as much as confidentiality.

Every byte from the network is untrusted. The routes are in `syncserver/src/server/mod.rs`:

- Tokenserver, `GET /1.0/{application}/{version}`. Only `sync/1.5` is used. Input:
  `Authorization: Bearer <FxA OAuth token>`, `X-KeyID` (keys_changed_at and client state) and
  `X-Client-State`. Token verification is in `tokenserver-auth/src/oauth/` (`native.rs`, plus
  `py.rs` and `verify.py`, which embed PyFxA under the `py_verifier` feature). Header parsing and
  the key-change rules are in `syncserver/src/tokenserver/extractors.rs`. User lookup, creation,
  retirement and node assignment are in `tokenserver-db/` and its backends. The response carries a
  signed token and a derived HAWK secret (`tokenserver-auth/src/token/`).
- Storage API under `/1.5/{uid}/` (`docs/src/syncstorage/api-1.5.md`): `info/*`, `storage`,
  `storage/{collection}` and `storage/{collection}/{bso}`. Requests are authenticated with HAWK
  (`syncserver/src/web/auth.rs`). The token is checked against a signing key derived from the
  master secret, the MAC against the derived secret, and the `uid` in the path must match the
  token (`syncserver/src/web/extractors/hawk_identifier.rs`). Any user can get a valid credential
  for their own account, so treat everything else in an authenticated request as hostile: query
  parameters (`ids`, `newer`, `older`, `limit`, `offset`, `sort`, `full`, `batch`, `commit`), the
  `X-If-*` and `X-Weave-*` headers, and JSON or `application/newlines` bodies
  (`syncserver/src/web/extractors/`).
- `POST /1.0/webhooks/fxa/events`, off by default (`fxa_webhook_enabled`). Takes a Security Event
  Token (SET) from FxA that can retire a user or update their generation.
- `DELETE /1.0/users/{fxa_uid}/storage`, off by default (`fxa_delete_data_enabled`). Takes an
  FxA-signed delete assertion. Tokenserver then mints its own HAWK credential and asks the user's
  storage node to delete their data.
- No authentication: `/__heartbeat__`, `/__lbheartbeat__`, `/__version__`, `/__error__`, `/`,
  `/api-doc/openapi.json` and `/swagger-ui/`.

FxA signs OAuth tokens, webhook SETs and delete assertions with the same issuer. Only the
audience and type checks keep them apart, and startup refuses configs whose audiences overlap
(`tokenserver-settings/src/lib.rs`).

Trusted: the config file and `SYNC_*` environment variables (including `master_secret`), database
contents, the FxA service and its signing keys, the GCS payload bucket, Pub/Sub messages, the node
URLs in the Tokenserver `nodes` table, and the operators who run the scripts in `tools/`.

## Properties we rely on

These are what we most want to hear about if they break.

1. A credential for one user never lets anyone read, write or delete another user's data, on any
   route or backend. Storage rows are keyed by the identity in the token (`UserIdentifier` in
   `syncstorage-db-common/src/lib.rs`). Batch ids, paging offsets and payload links must stay
   within the user and collection they belong to.
2. Tokenserver only issues a credential for the FxA user named in a valid OAuth token with the
   `https://identity.mozilla.com/apps/oldsync` scope. It rejects key and generation rollback (an
   older `keys_changed_at`, a client state it has seen before) and retired users
   (`docs/src/tokenserver/tokenserver.md`, `docs/src/tokenserver/tokenserver-api.md`).
3. HAWK tokens expire. Only `GET /1.5/{uid}/info/collections` accepts an expired token, on
   purpose.
4. Each FxA credential type only works where it belongs. An OAuth access token or a webhook SET
   must not authorize a delete, and a delete assertion must not drive the webhook or get a token.
5. Size and count limits (`ServerLimits` and per-collection overrides in
   `syncstorage-settings/src/lib.rs`, and quota on Spanner) apply before the server buffers or
   stores the data.
6. Secrets stay secret. The master secret, derived HAWK secrets, OAuth tokens, SETs and delete
   assertions never appear in responses, logs, metrics or Sentry. Logs and metrics identify users
   by the hashed fxa uid.
7. Payload offload (Spanner only, opt-in per collection, `syncserver/src/web/payload_offload.rs`):
   only the server sets `payload_link`. A client can never supply one (see `skip_deserializing`
   on `BatchBsoBody`). Object names are `{prefix}/{fxa_uid}/{uuid}`, and a read only resolves
   links stored on the requesting user's own rows.
8. The offload reconciler (`tools/payload-reconciler/`, fed by the change stream through
   `tools/payload-link-dataflow/` and Pub/Sub) never deletes an object a live `bsos` row points
   at, and finalizes every object a committed row points at. This has to hold through Pub/Sub
   redelivery, out-of-order records, batch commits (tagged `batch_commit`; they move a link from
   `batch_bsos` to `bsos` and must not delete), TTL expiry and cascade deletes. The full list of
   invariants is under "Why it holds together" in `docs/src/payload-offload/overview.md`.

## Components that matter most / least

- Most important: `syncserver/src/web/auth.rs`; `syncserver/src/web/extractors/` (especially
  `hawk_identifier.rs`, `batch_request.rs` and the body and query extractors);
  `syncserver/src/web/handlers.rs`; `syncserver/src/tokenserver/`; `tokenserver-auth/`;
  `syncstorage-db/` and `syncstorage-spanner/`; `tokenserver-db/` and `tokenserver-mysql/`;
  `syncserver/src/web/payload_offload.rs`; `tools/payload-reconciler/`; error rendering in
  `syncserver/src/error.rs` and `syncserver/src/web/error.rs`.
- The reconciler's input comes from our own change stream, Dataflow job and Pub/Sub topic, so we
  do not treat the message format as hostile. Its decisions are fully in scope even without an
  attacker: a logic error that deletes a live payload, or leaves a committed one unfinalized for
  the lifecycle policy to delete, loses user data. `tools/payload-link-dataflow/` (Java, a
  customized upstream template) is in scope for the same reason, but it is not built in this
  image, so review it by reading.
- In scope, lower priority: `syncstorage-mysql/`, `syncstorage-postgres/` and
  `tokenserver-postgres/` (self-hosted only), `syncserver/src/web/middleware/`,
  `syncserver-common/`, `syncserver-db-common/` and `glean/`.
- In scope only for data a client can store: `tools/tokenserver/purge_old_records.py`, which runs
  in production on records clients created. Input that makes it delete another user's data is in
  scope. Anything that needs control of its config is not.
- Out of scope: `tools/integration_tests/`, `tools/syncstorage-loadtest/`,
  `tools/tokenserver/loadtests/`, `tools/examples/`, `tools/hawk/`, `tools/fxa_delete/`, the
  other operator scripts in `tools/tokenserver/`, `tools/spanner/` and `tools/postgres/`,
  `docker/`, `docs/`, test modules and `test_utils.rs` files, and anything only built with the
  `no_auth` feature.
- Third-party crates and PyFxA: in scope only where we misuse them, or where a bug in them is
  reachable with client-controlled data.

## How to exercise it

- `/src/target/debug` has the workspace and its tests prebuilt for two feature sets:
  `$SPANNER_FEATURES` (Spanner storage, MySQL Tokenserver, what production runs) and the default
  MySQL features. `target/debug/syncserver` is the MySQL build. Rebuild offline with
  `cargo build --offline --locked` (add `$SPANNER_FEATURES` for Spanner).
- `bash .oss-scanner/start-services.sh db` starts MariaDB with the databases the tests expect, and
  `. .oss-scanner/env.sh` sets the matching environment. Then `cargo test --offline --locked
  --workspace` runs the MySQL unit tests. They share the database, so they run one at a time.
- `bash .oss-scanner/start-services.sh server` also starts the mock FxA server on :6000 and
  syncserver with Tokenserver on :8000. This is the easiest way to reproduce a finding over HTTP:
  get a token from `/1.0/sync/1.5`, then sign storage requests with HAWK.
  `tools/integration_tests/helpers.py` and `tools/integration_tests/tokenserver/helpers.py` have
  working clients for both. To run the suite: `cd tools/integration_tests && python3 -m pytest .
  --ignore=tokenserver/test_e2e.py --ignore=test_payload_link_reconciliation.py`.
- The mock FxA server (`tools/integration_tests/tokenserver/mock_fxa_server.py`) accepts any
  token and returns whatever the token tells it to. So a finding cannot rest on the mock accepting
  a token. It has to show syncserver accepting something real FxA would not have signed, or
  misusing a token FxA did sign.
- `cd tools/payload-reconciler && python3 -m pytest .` runs the reconciler's tests, which use a
  mocked GCS client. That is the easiest way to show a reconciler finding: build the change
  record or Pub/Sub message, call the handler, and assert on the GCS calls it makes.
- The Spanner tests need the Spanner emulator, and the offload end-to-end tests need a GCS
  emulator. Neither is in this image. Show Spanner-only findings by reading the code, or with unit tests that do not
  touch the database.
- `bash .oss-scanner/ci.sh` runs fmt, clippy for both feature sets, the unit tests and the
  integration tests.

## How you rate severity

We use Mozilla's ratings (sec-critical, sec-high, sec-moderate, sec-low), refined by the lists
below. Issues only reachable through the MySQL or Postgres storage backends, or the Postgres
Tokenserver backend, are rated one level lower than they would be otherwise. Mozilla does not run
those in production, but self-hosters do, so report them.

### Critical

- Reading, writing or deleting another user's sync data, or getting a valid credential for
  another user, with nothing more than an ordinary account of your own. Examples: forging a HAWK or
  Tokenserver token, getting around the path `uid` check, using another user's batch id or payload
  link, or using one FxA credential type where another is required (such as deleting a user's
  data with an OAuth access token).
- Remote code execution in syncserver.
- Disclosure of the master secret.

### High

- The cross-user access above when it needs an unlikely precondition: winning a narrow race,
  guessing an unguessable value, or a non-default setting.
- SQL injection or query manipulation reachable from any request, authenticated or not.
- Making the server send requests to attacker-chosen hosts or GCS objects.
- Defeating key or generation rollback protection, bringing back a retired user, or getting a
  write accepted with an expired token.
- Leaking OAuth tokens, SETs, derived HAWK secrets or another user's fxa uid in a response.
- The reconciler deleting an object a live row still points at, or failing to finalize one so the
  lifecycle policy deletes it. Either loses committed data, for any user whose records hit the
  case.

### Medium

- Denial of service from one request or one account that affects other users: panics, unbounded
  memory or CPU before the size limits apply, resource exhaustion before authentication, or
  starving the database connection pool.
- Getting around per-collection limits or quota.
- Server bugs that lose or corrupt a user's own data: broken timestamp ordering, a batch commit
  that is not atomic, `X-If-Unmodified-Since` being ignored, or the offload path serving the wrong
  payload.
- The reconciler leaking objects: never deleting ones no row points at, beyond the 30 day
  lifecycle backstop.
- Secrets written to logs, metrics or Sentry.

### Low

- Issues that only affect the requesting user's own account and do not lose data.
- Internal details (stack traces, SQL, file paths) in error responses.
- Raw fxa uids or emails in logs.
- Anything that needs control of a trusted input: config, a database, FxA's signing keys, the GCS
  bucket, the ability to publish to Pub/Sub, or an operator script. The reconciler mishandling
  messages our own pipeline produces is not in this group; see High.

## Anything to leave alone

- `/info/collections` accepting expired tokens, and revoked FxA sessions continuing to sync until
  their token expires. Both are documented and on purpose.
- The unauthenticated Dockerflow endpoints, `/__error__` returning an error on purpose, and the
  published OpenAPI spec and Swagger UI.
- CORS defaulting to `*`. Auth uses the `Authorization` header, not cookies. Report it only with a
  concrete cross-origin attack.
- The `no_auth` feature, which turns auth off for local testing and is never in a release build.
- Rate limiting and abuse spread across many accounts. That is handled in front of the service.
- BrowserID and the other legacy flows described in `docs/`. BrowserID support has been removed.
- Client-side encryption and Firefox client behavior, which live outside this repo.
- Weak or default secrets in example configs, docker compose files, tests and
  `.oss-scanner/env.sh`.
