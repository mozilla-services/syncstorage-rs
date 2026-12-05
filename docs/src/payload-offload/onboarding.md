# Onboarding an Offloaded Collection

The offload feature requires the Spanner build.  It applies to every payload in
an opted-in collection, regardless of size.  Existing inline records stay
inline until rewritten.  Enabling payload-offloading has no direct effect on
limits.

## Prerequisites

- Apply the payload-offload DDL in `syncstorage-spanner/src/schema.ddl`.
- Provision the payload bucket, lifecycle policy, IAM, Dataflow job, Pub/Sub
  subscription and reconciler for the target environment. See
  [GCP Infrastructure](../tools/payload-offload-infrastructure.md) and
  [Reconciliation Pipeline](../tools/payload_link_reconciler.md).
- Confirm syncserver can upload, read and delete objects, and the reconciler
  can finalize and delete them. The reconciler's `GCS_PAYLOAD_BUCKET` must match
  syncserver's bucket.

## Rolling deploys: disable transaction exclusion first

**Turn transaction exclusion off for the duration of any rollout that changes
`SYNC_SYNCSTORAGE__GCS_PAYLOAD_OFFLOAD_COLLECTIONS`, in either direction.**

A rolling deploy runs two pod generations side by side with different offload
lists. `payload_link_changes` captures a write transaction only when the pod
handling it considers the collection offloaded, so for as long as the
generations disagree, a pod holding the stale list will exclude a transaction
that touches a row the other generation gave a `payload_link`:

1. A new pod handles `PUT /storage/C/bso1`, uploads the object and writes
   `payload_link`. Its list has C, so the transaction is captured and the
   reconciler finalizes the object -- pinning `customTime` out of reach of the
   bucket lifecycle policy.
2. An old pod handles a delete or an overwrite of that same BSO. Its list does
   not have C, so the transaction is excluded. An inline overwrite nulls
   `payload_link` just as a delete drops the row, and neither produces a
   change record.

The reconciler never hears about step 2, so that object is orphaned for good:
nothing else deletes a finalized object. This needs no unusual interleaving --
the load balancer spreads one user's requests across pods, so any delete or
overwrite of a BSO the other generation wrote will do it, anywhere in the
rollout window.

Spanner ignores the per-transaction flag entirely while the stream itself opts
out, which buys a safe window with no deploy and no config change:

1. Disable exclusion:

   ```sql
   ALTER CHANGE STREAM payload_link_changes SET OPTIONS (
     retention_period = '7d',
     value_capture_type = 'OLD_AND_NEW_VALUES',
     allow_txn_exclusion = false
   );
   ```

2. Roll out the list change. Wait until every pod is on the new config.
3. Re-enable exclusion by repeating the statement with
   `allow_txn_exclusion = true`.

Restate every option in both statements. Whether `SET OPTIONS` merges with or
replaces the existing option set is undocumented, so naming only the option
being changed risks silently resetting `retention_period` and
`value_capture_type`.

While exclusion is off the stream captures every write in the database, which
is the volume it carried before exclusion existed. That is the whole cost, and
it is also why this doubles as the fastest rollback of the feature: DDL only,
no redeploy.

## Configure and deploy

- Open the rollout window first, per
  [Rolling deploys](#rolling-deploys-disable-transaction-exclusion-first).
- Set `SYNC_SYNCSTORAGE__GCS_PAYLOAD_BUCKET` to the bucket name (without
  `gs://`) if it's not yet set.
- Append the collection name to
  `SYNC_SYNCSTORAGE__GCS_PAYLOAD_OFFLOAD_COLLECTIONS`. Use commas without
  spaces, e.g. `bookmarks,newtab-images`.
- If larger payloads are needed, merge an entry into
   `SYNC_SYNCSTORAGE__LIMITS__COLLECTIONS`:

   ```json
   {"newtab-images":{"max_record_payload_bytes":20971520,"max_post_bytes":26214400,"max_request_bytes":26218496}}
   ```

   Unspecified fields inherit global limits.

Deploy, and check whether `GET /1.5/1/info/configuration` advertises the
intended collection overrides, if configured. Close the rollout window once
every pod is on the new config.

## Offboarding a collection

**Do not remove a collection from
`SYNC_SYNCSTORAGE__GCS_PAYLOAD_OFFLOAD_COLLECTIONS` until its GCS objects are
gone.**

`SYNC_SYNCSTORAGE__GCS_PAYLOAD_OFFLOAD_COLLECTIONS` picks which writes reach
the `payload_link_changes` change stream: writes to any collection outside the
list are excluded from it, because such collections hold no `payload_link` and
their change records would only be discarded by the reconciler.

A collection that was offloaded keeps its `payload_link` rows after the name is
removed from the list. From the moment it leaves the list, its deletes stop
producing change records, the reconciler never learns of them, and every one of
its remaining GCS objects is orphaned permanently -- the reconciler is the only
thing that deletes them.

To offboard:

1. Stop writes to the collection, or accept that new writes land inline.
2. Remove the collection's `payload_link` rows (a delete of each BSO, or let
   the row-deletion-policy TTL expire them) and wait for the reconciler to
   delete the corresponding objects. Confirm the bucket prefix is empty.
3. Only then remove the name from
   `SYNC_SYNCSTORAGE__GCS_PAYLOAD_OFFLOAD_COLLECTIONS` and deploy -- inside a
   rollout window, as above. The generations disagree on the way out too, and
   a collection drained in step 2 can still pick up fresh `payload_link` rows
   from whichever pods have yet to be replaced.

If a collection has already been removed prematurely, re-add it, drain it as
above, then remove it again. Objects orphaned in the meantime have to be
reconciled by hand against the `bsos`/`batch_bsos` rows.

See [Configuration](../config.md#syncstorage-payload-off-load) for all settings.

