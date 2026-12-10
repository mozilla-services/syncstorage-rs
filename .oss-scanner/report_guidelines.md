# How we would like reports written

Readers are the syncstorage-rs maintainers. Be terse: cut prose, never evidence. Do not explain
Sync, HAWK or OAuth, or restate the threat model.

## Layout and length

Under one page excluding code, with these sections:

1. Title: `<crate or area>: <what goes wrong>`, for example
   `syncserver: commit accepts a batch id from another collection`.
2. Summary: the defect, its consequence and its severity under `threat_model.md`, in two or
   three sentences.
3. Root cause: the scanned commit, `file:line` of the code that makes the wrong decision, and the
   path from the request to it (route, extractor, handler, database call).
4. Preconditions: the attacker's position (no credential, their own account, FxA, operator), the
   backend (Spanner, MySQL, Postgres) and any non-default setting (payload offload, the FxA
   webhook, the delete endpoint, quota).
5. Reproduction: the request sequence or test, the command, and the verbatim output on the
   scanned commit.
6. Fix: what the patch changes and why, and the proposed commit message.

## What every report should state

- Which storage backends are affected, and whether each one was checked or assumed.
- Whether the finding holds with default settings or needs a non-default one.
- Which claims were verified by running code, and how (unit test, local server, mock FxA), and
  which only by reading it.
- For anything involving FxA credentials: which type (OAuth token, SET, delete assertion), and
  whether real FxA could have issued the one used.

## Style

- One root cause per report.
- `file:line` for every code claim; quote code rather than describe it. No CVSS vectors or
  disclosure boilerplate.
- Use the terms from the code and docs: BSO, collection, batch, node, uid, fxa_uid, fxa_kid,
  generation, keys_changed_at, client state. Label hypotheses as such.
- Never include real secrets, tokens or user ids. The test values in `.oss-scanner/env.sh` are
  fine.
