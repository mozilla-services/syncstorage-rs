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

**Offboarding is experimental.** The intent is that a collection, once
offloaded, stays offloaded -- that is what the rest of the design assumes.
This is written down because the need could still arise, say a problem with
the bucket, the reconciler, or the collection's shape, not because taking a
collection back out is a routine operation.

**Do not re-enable transaction exclusion until the collection's GCS objects
are gone.**

`SYNC_SYNCSTORAGE__GCS_PAYLOAD_OFFLOAD_COLLECTIONS` does double duty: it
decides both which collections off-load and which writes reach the
`payload_link_changes` change stream. Those two cannot currently be separated,
which is what makes offboarding awkward -- see
[a separate tracking list](#future-work-a-separate-tracking-list) below.

A collection that was offloaded keeps its `payload_link` rows after the name
leaves the list. From that moment its deletes stop producing change records,
the reconciler never learns of them, and each of its remaining GCS objects is
orphaned permanently -- the reconciler is the only thing that deletes a
finalized object.

The way through is to keep the stream capturing everything for the whole
drain, so the collection can leave the list while the reconciler still sees
its writes:

1. Disable transaction exclusion (`allow_txn_exclusion = false`, as above) and
   leave it off for the whole of steps 2 and 3, not just the deploy. Every
   step below depends on the reconciler still seeing this collection's writes
   after it leaves the list.
2. Remove the name from `SYNC_SYNCSTORAGE__GCS_PAYLOAD_OFFLOAD_COLLECTIONS`
   and deploy. New writes now land inline, and an inline write nulls the row's
   `payload_link` -- which the reconciler sees, and deletes the object that
   link pointed at.
3. Drain the rest. Ordinary client churn and the row-deletion-policy TTL
   release most of it; force the remainder by deleting those BSOs or by
   migrating them back inline, as below. Confirm no objects remain for the
   collection. Object names are
   `{prefix}/{fxa_uid}/{collection_id}/{uuid}`, so that check is a scan
   filtered on the `collection_id` path component or the object's
   `collection_id` metadata, not a single prefix listing. Objects written
   before that naming shipped carry neither and have to be matched against
   `bsos` / `batch_bsos` instead.
4. Re-enable exclusion (`allow_txn_exclusion = true`). Only now is the
   collection's absence from the list safe, because none of its rows hold a
   `payload_link` whose removal needs reporting.

Left to churn and TTL alone, step 3 takes as long as it takes every BSO in the
collection to be rewritten or expire, and exclusion is off across the whole
database for all of it. An offboard therefore forfeits the change stream's
space saving until it finishes, which is a further reason to treat it as a
last resort.

A migration is what bounds that window: a job that reads each object from GCS
and rewrites its row with `payload` set and `payload_link` NULL, which the
reconciler sees as a release and deletes the object. `tools/spanner/` is the
natural home for it. It needs GCS read plus Spanner write, and has to preserve
the exactly-one-of invariant on `payload` / `payload_link` -- a row with both
set, or neither, is rejected on read. Running it while exclusion is off (step
1) is what makes its rewrites visible to the reconciler.

A migration only works below the inline ceiling, though. `payload` is a
Spanner `STRING(MAX)` column, capped at 2,621,440 bytes, which is also the
default `max_record_payload_bytes`. A collection that raised that limit -- the
`newtab-images` example above allows 20 MiB -- will hold objects too large to
go back inline at all, and for those deletion or expiry is the only drain. A
collection offloaded *because* its payloads are large is precisely the one a
migration cannot fully rescue.

If a collection was removed from the list while exclusion was on, it has been
orphaning objects ever since. Disable exclusion immediately to stop the
bleeding -- DDL only, no deploy -- then reconcile the already-orphaned objects
by hand against `bsos` / `batch_bsos`. Re-adding the collection to the list
does not recover objects whose rows are already gone.

## Future work: a separate tracking list

Both the rollout window and the awkward offboard above come from one setting
answering two questions. A second setting -- every collection that has *ever*
been offloaded, whose transactions stay visible to the change stream whether
or not it is currently off-loading -- would separate them:

- **Onboarding:** add the collection to the tracking list, let that roll out,
  then add it to the offload list. No pod would ever exclude a collection
  another pod is writing links for, so the rollout window stops being
  necessary.
- **Offboarding:** drop it from the offload list so writes go inline, drain
  while the tracking list keeps the stream watching it, then drop it from the
  tracking list. Exclusion stays on throughout, instead of being disabled
  database-wide for the duration.

The cost is a second list to keep correct: it has to be a superset of the
offload list, and a name taken off it too early has exactly the consequences
described above. This is not implemented. It is recorded here as the known fix
if offboarding ever stops being hypothetical.

See [Configuration](../config.md#syncstorage-payload-off-load) for all settings.

