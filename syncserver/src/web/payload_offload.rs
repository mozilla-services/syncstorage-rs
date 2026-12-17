//! Optional offload of BSO payloads to Google Cloud Storage.
//!
//! When `gcs_payload_bucket` is set and the request's collection appears in
//! `gcs_payload_offload_collections` (both in syncstorage settings), the BSO
//! write handlers upload the incoming payload to GCS prior to opening the
//! database transaction. The returned object URL is written to the BSO
//! `payload_link` column, the payload's byte length to `payload_size`, and the
//! inline `payload` field is cleared.
//!
//! On the read path, BSOs with a `payload_link` set have their payload
//! resolved by downloading from GCS after the database transaction commits,
//! and `payload_link` is cleared before the response is rendered.
//!
//! Object names are formatted as `{gcs_payload_prefix}/{fxa_uid}/{collection_id}/{uuid}`.
//!
//! Objects are written with the custom metadata `committed=false` and a
//! `customTime` set to upload time; a later step flips `committed` to `true`
//! once the database row is durably visible. The objects also carry
//! `bso_id`, `fxa_kid`, `original_size`, and `format_version`.

use std::{
    collections::HashMap,
    time::{Duration, Instant, SystemTime},
};

use google_cloud_auth::credentials::anonymous;
use google_cloud_storage::client::{Storage, StorageControl};
use syncserver_common::Metrics;
use syncstorage_db::UserIdentifier;
use uuid::Uuid;

use crate::{
    error::{ApiError, ApiErrorKind},
    server::ServerState,
};

const COMMITTED_METADATA_KEY: &str = "committed";

/// Custom metadata keys
const COLLECTION_ID_METADATA_KEY: &str = "collection_id";
const BSO_ID_METADATA_KEY: &str = "bso_id";
const FXA_KID_METADATA_KEY: &str = "fxa_kid";
/// Byte length of the payload as received
const ORIGINAL_SIZE_METADATA_KEY: &str = "original_size";
const FORMAT_VERSION_METADATA_KEY: &str = "format_version";
const FORMAT_VERSION: &str = "1";

/// Counter for the best-effort GCS cleanup that runs when the database
/// transaction of an offloading write fails. Tagged with the `handler` that
/// issued it, a `result` of `success` or `failure`, and on failure a `reason`.
const CLEANUP_METRIC: &str = "storage.gcs.payload.cleanup";

/// Timing for a single payload upload, tagged with a `result` of `success` or
/// `error`. Statsd timers carry their own count, so there is no separate
/// counter for the number of uploads.
const UPLOAD_METRIC: &str = "storage.gcs.payload.upload";

/// Payload bytes written to GCS, as a monotonic counter. Answers throughput:
/// how many bytes per second are moving, which a histogram cannot give.
const UPLOAD_BYTES_METRIC: &str = "storage.gcs.payload.upload.bytes";

/// Distribution of individual payload sizes in bytes, tagged with `op`
/// (`upload` or `download`).
///
/// A histogram rather than a tag on the timings, which would be unbounded
/// cardinality, and rather than only the byte counters above, which give a
/// total and therefore a mean but no percentiles. This project exists to raise
/// a size ceiling, so the tail is the part worth seeing.
const SIZE_METRIC: &str = "storage.gcs.payload.size";

/// Timing for a single payload download. Tagged as [`UPLOAD_METRIC`].
const DOWNLOAD_METRIC: &str = "storage.gcs.payload.download";

/// Payload bytes read back from GCS. See [`UPLOAD_BYTES_METRIC`].
const DOWNLOAD_BYTES_METRIC: &str = "storage.gcs.payload.download.bytes";

/// Counts GCS object reads by the `committed` tag. `true` means the reconciler
/// finalized the object. `false` means the database row is committed but the
/// reconciler has yet to finalize the object and may have missed it. `unknown`
/// means the object's `committed` metadata is missing or unrecognized.
const DOWNLOAD_COMMITTED_METRIC: &str = "storage.gcs.payload.download.committed";

/// Timing for the compensating delete, so all three GCS operations report
/// latency rather than just upload and download. [`CLEANUP_METRIC`] already
/// counts the outcomes; this says how long they took. It runs while a write
/// is already failing, so a slow delete there adds to an error response.
const CLEANUP_TIMING_METRIC: &str = "storage.gcs.payload.cleanup.duration";

/// Tag values for [`SIZE_METRIC`] and [`BATCH_METRIC`]'s `op`.
pub const OP_UPLOAD: &str = "upload";
pub const OP_DOWNLOAD: &str = "download";

/// How long one request spent on GCS in total, covering all of its BSOs.
/// Tagged with `op` (`upload` or `download`) and the `handler` that ran it.
///
/// This is the delay the client waits through, and the per-object timings
/// cannot be added up to get it. A request works on up to
/// `gcs_payload_max_concurrency` objects at once, so its total lands
/// somewhere between the slowest single object and the sum of all of them,
/// depending on how the objects pack into batches. Only the caller, which
/// spans the whole set, can measure it.
const BATCH_METRIC: &str = "storage.gcs.payload.batch";

#[derive(Clone, Copy)]
pub struct OffloadBucket<'a> {
    name: &'a str,
    prefix: &'a str,
}

/// Whether `collection` is opted into payload off-load.
///
/// Deliberately independent of [`ServerState::gcs_payload_bucket`]: a node
/// with off-load switched off can still hold `payload_link` rows written
/// earlier, and those rows' change records must keep reaching the reconciler.
/// Callers that need to *write* an off-loaded payload want
/// [`offload_bucket`] instead.
pub fn is_offload_collection(state: &ServerState, collection: &str) -> bool {
    state
        .gcs_payload_offload_collections
        .iter()
        .any(|c| c == collection)
}

/// Return the configured GCS bucket and prefix for collections opted into payload offload.
pub fn offload_bucket<'a>(state: &'a ServerState, collection: &str) -> Option<OffloadBucket<'a>> {
    let name = state.gcs_payload_bucket.as_deref()?;
    is_offload_collection(state, collection).then_some(OffloadBucket {
        name,
        prefix: state.gcs_payload_prefix.as_str(),
    })
}

/// Build a GCS client honoring the `endpoint` override. When the override is
/// set we additionally use anonymous credentials so the SDK does not attempt
/// to acquire Application Default Credentials against a mock server. This is
/// opt-in via the `SYNC_SYNCSTORAGE__GCS_ENDPOINT` setting (unset in prod
/// deployments); setting it to the wrong value in prod would immediately break
/// offload, so the opt-in is self-defeating as a stealth-security-degradation
/// vector.
pub async fn build_client(endpoint: Option<&str>) -> Result<Storage, ApiError> {
    let mut builder = Storage::builder();
    if let Some(endpoint) = endpoint {
        builder = builder
            .with_endpoint(endpoint)
            .with_credentials(anonymous::Builder::new().build());
    }
    builder
        .build()
        .await
        .map_err(|e| ApiErrorKind::Internal(format!("GCS builder error: {e}")).into())
}

/// Upload `payload` to the bucket under the key `{prefix}/{fxa_uid}/{collection_id}/{uuid}`
/// and return the resulting `gs://` URL.
///
/// The object is written with a `customTime` of the upload moment and custom metadata:
/// `committed=false`, plus the fields `collection_id`, `bso_id`, `fxa_kid`, `original_size`, and
/// `format_version`.
pub async fn upload_payload(
    client: &Storage,
    bucket: OffloadBucket<'_>,
    user_id: &UserIdentifier,
    collection_id: i32,
    bso_id: &str,
    payload: String,
    metrics: &Metrics,
) -> Result<String, ApiError> {
    let object_name = format!(
        "{}/{}/{}/{}",
        bucket.prefix,
        user_id.fxa_uid,
        collection_id,
        Uuid::new_v4().simple()
    );

    // Capture the length here. The `payload` value moves into the upload call below.
    let original_size = payload.len();

    let custom_time: wkt::Timestamp = SystemTime::now()
        .try_into()
        .map_err(|e| ApiErrorKind::Internal(format!("custom_time: {e}")))?;

    let started = Instant::now();
    let result = client
        .write_object(bucket_path(bucket.name), object_name.clone(), payload)
        .set_metadata([
            (COMMITTED_METADATA_KEY.to_string(), "false".to_string()),
            (
                COLLECTION_ID_METADATA_KEY.to_string(),
                collection_id.to_string(),
            ),
            (BSO_ID_METADATA_KEY.to_string(), bso_id.to_owned()),
            (FXA_KID_METADATA_KEY.to_string(), user_id.fxa_kid.clone()),
            (
                ORIGINAL_SIZE_METADATA_KEY.to_string(),
                original_size.to_string(),
            ),
            (
                FORMAT_VERSION_METADATA_KEY.to_string(),
                FORMAT_VERSION.to_owned(),
            ),
        ])
        .set_custom_time(custom_time)
        .send_buffered()
        .await;

    record_op(metrics, UPLOAD_METRIC, started.elapsed(), result.is_ok());
    result?;
    // Only record bytes that actually landed, so these stay a measure of what
    // GCS holds rather than what we attempted.
    metrics.count(UPLOAD_BYTES_METRIC, original_size as i64);
    record_size(metrics, OP_UPLOAD, original_size);

    Ok(format!("gs://{}/{object_name}", bucket.name))
}

/// Record one payload's size against [`SIZE_METRIC`].
fn record_size(metrics: &Metrics, op: &str, bytes: usize) {
    metrics.histogram_with_tags(
        SIZE_METRIC,
        bytes as u64,
        HashMap::from([("op".to_owned(), op.to_owned())]),
    );
}

/// Emit a per-object timing for `label`, tagged with the operation's outcome.
fn record_op(metrics: &Metrics, label: &str, elapsed: Duration, ok: bool) {
    let result = if ok { "success" } else { "error" };
    metrics.timing_with_tags(
        label,
        elapsed.as_millis() as u64,
        HashMap::from([("result".to_owned(), result.to_owned())]),
    );
}

/// Emit [`BATCH_METRIC`] for the concurrent GCS batch a request just finished.
///
/// `op` is `upload` or `download`; `handler` names the request handler, using
/// the same labels as its `request.*` API metric.
///
/// `ok` becomes a `result` tag. A batch that fails stops early, so its time
/// is not comparable to one that ran to completion and the two have to be
/// separable.
pub fn record_batch(metrics: &Metrics, op: &str, handler: &str, elapsed: Duration, ok: bool) {
    metrics.timing_with_tags(
        BATCH_METRIC,
        elapsed.as_millis() as u64,
        HashMap::from([
            ("op".to_owned(), op.to_owned()),
            ("handler".to_owned(), handler.to_owned()),
            (
                "result".to_owned(),
                if ok { "success" } else { "error" }.to_owned(),
            ),
        ]),
    );
}

/// Download payload bytes from a `gs://{bucket}/{object}` URL produced by
/// [`upload_payload`] and return them as a UTF-8 string.
pub async fn download_payload(
    client: &Storage,
    gs_url: &str,
    metrics: &Metrics,
) -> Result<String, ApiError> {
    let (bucket, object) = parse_gs_url(gs_url)?;

    // Times the whole read, streaming included: the chunk loop in
    // `read_object` is where a large payload actually spends its time, so
    // stopping at `send()` would measure almost nothing.
    let started = Instant::now();
    let result = read_object(client, bucket, object).await;
    record_op(metrics, DOWNLOAD_METRIC, started.elapsed(), result.is_ok());

    let (bytes, committed) = result?;
    metrics.incr_with_tag(DOWNLOAD_COMMITTED_METRIC, COMMITTED_METADATA_KEY, committed);
    metrics.count(DOWNLOAD_BYTES_METRIC, bytes.len() as i64);
    record_size(metrics, OP_DOWNLOAD, bytes.len());

    String::from_utf8(bytes)
        .map_err(|e| ApiErrorKind::Internal(format!("invalid utf-8 in GCS payload: {e}")).into())
}

/// Read an object's bytes and commit status.
async fn read_object(
    client: &Storage,
    bucket: &str,
    object: &str,
) -> Result<(Vec<u8>, &'static str), ApiError> {
    let mut response = client
        .read_object(bucket_path(bucket), object.to_string())
        .send()
        .await?;

    let mut bytes = Vec::new();
    while let Some(chunk) = response.next().await.transpose()? {
        bytes.extend_from_slice(&chunk);
    }
    let object = response.object();
    let committed = match object
        .metadata
        .get(COMMITTED_METADATA_KEY)
        .map(String::as_str)
    {
        Some("true") => "true",
        Some("false") => "false",
        _ => "unknown",
    };
    Ok((bytes, committed))
}

pub async fn build_control_client(endpoint: Option<&str>) -> Result<StorageControl, ApiError> {
    let mut builder = StorageControl::builder();
    if let Some(endpoint) = endpoint {
        builder = builder
            .with_endpoint(endpoint)
            .with_credentials(anonymous::Builder::new().build());
    }
    builder
        .build()
        .await
        .map_err(|e| ApiErrorKind::Internal(format!("GCS builder error: {e}")).into())
}

/// The write handler a [`CLEANUP_METRIC`] emission came from.
#[derive(Clone, Copy, Debug)]
pub enum CleanupHandler {
    PutBso,
    PostCollection,
}

impl CleanupHandler {
    fn as_str(self) -> &'static str {
        match self {
            Self::PutBso => "put_bso",
            Self::PostCollection => "post_collection",
        }
    }
}

/// The outcome of a cleanup attempt, as the `result` and `reason` tags.
#[derive(Clone, Copy, Debug)]
enum CleanupResult {
    Success,
    /// The `gs://` URL did not parse, so no delete was issued.
    InvalidUrl,
    /// GCS rejected the delete.
    GcsError,
}

impl CleanupResult {
    fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::InvalidUrl | Self::GcsError => "failure",
        }
    }

    /// The `reason` tag, set for the failure variants only.
    fn reason(self) -> Option<&'static str> {
        match self {
            Self::Success => None,
            Self::InvalidUrl => Some("invalid_url"),
            Self::GcsError => Some("gcs_error"),
        }
    }
}

/// Tags for a [`CLEANUP_METRIC`] emission from `handler` with `result`.
fn cleanup_tags(handler: CleanupHandler, result: CleanupResult) -> HashMap<String, String> {
    let mut tags = HashMap::from([
        ("handler".to_owned(), handler.as_str().to_owned()),
        ("result".to_owned(), result.as_str().to_owned()),
    ]);
    if let Some(reason) = result.reason() {
        tags.insert("reason".to_owned(), reason.to_owned());
    }
    tags
}

pub async fn delete_payload(
    client: &StorageControl,
    gs_url: &str,
    metrics: &Metrics,
    handler: CleanupHandler,
) -> Result<(), ApiError> {
    let (bucket, object) = parse_gs_url(gs_url).inspect_err(|_| {
        metrics.incr_with_tags(
            CLEANUP_METRIC,
            cleanup_tags(handler, CleanupResult::InvalidUrl),
        )
    })?;

    // Started after the URL parses: an unparseable URL issues no GCS call.
    let started = Instant::now();
    let result = client
        .delete_object()
        .set_bucket(bucket_path(bucket))
        .set_object(object)
        .send()
        .await;

    record_op(
        metrics,
        CLEANUP_TIMING_METRIC,
        started.elapsed(),
        result.is_ok(),
    );

    result
        .inspect(|_| {
            metrics.incr_with_tags(
                CLEANUP_METRIC,
                cleanup_tags(handler, CleanupResult::Success),
            )
        })
        .inspect_err(|e| {
            warn!("gcs payload cleanup failed for {gs_url}: {e}");
            metrics.incr_with_tags(
                CLEANUP_METRIC,
                cleanup_tags(handler, CleanupResult::GcsError),
            );
        })
        .map_err(|e| ApiErrorKind::Internal(format!("cannot delete GCS object: {e}")).into())
}

fn bucket_path(bucket: &str) -> String {
    format!("projects/_/buckets/{bucket}")
}

fn parse_gs_url(url: &str) -> Result<(&str, &str), ApiError> {
    url.strip_prefix("gs://")
        .and_then(|p| p.split_once('/'))
        .ok_or_else(|| ApiErrorKind::Internal(format!("invalid GCS URL: {url}")).into())
}

/// Reattach GCS results to their corresponding entries in `items` by index.
pub fn reattach_by_index<T, V>(
    items: &mut [T],
    results: impl IntoIterator<Item = (usize, V)>,
    mut apply: impl FnMut(&mut T, V),
) {
    for (i, value) in results {
        apply(&mut items[i], value);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        sync::{Arc, Mutex},
    };

    use cadence::{SpyMetricSink, StatsdClient};
    use crossbeam_channel::Receiver;
    use google_cloud_gax::{
        error::{
            Error,
            rpc::{Code, Status},
        },
        options::RequestOptions,
        response::Response,
    };
    use google_cloud_storage::{Result as GcsResult, client::StorageControl, model};
    use httptest::{Expectation, Server, matchers::request, responders::status_code};

    use super::*;

    /// A [`Metrics`] that records every statsd line, alongside the receiver
    /// those lines arrive on.
    fn recording_metrics() -> (Metrics, Receiver<Vec<u8>>) {
        let (recorded, sink) = SpyMetricSink::new();
        let client = StatsdClient::builder("", sink).build();
        (
            Metrics {
                client: Some(Arc::new(client)),
                tags: HashMap::default(),
                timer: None,
            },
            recorded,
        )
    }

    /// Every statsd line emitted so far, joined for substring assertions.
    fn emitted(recorded: &Receiver<Vec<u8>>) -> String {
        recorded
            .try_iter()
            .map(|line| String::from_utf8(line).expect("statsd line was not utf-8"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[actix_rt::test]
    async fn download_counts_committed_status_per_completed_object() {
        let mut server = Server::run();
        let client = build_client(Some(&format!("http://{}", server.addr())))
            .await
            .unwrap();
        let (metrics, recorded) = recording_metrics();
        let url = "gs://test-bucket/object";

        for (header, expected) in [
            (Some("true"), "true"),
            (Some("false"), "false"),
            (None, "unknown"),
            (Some("unexpected"), "unknown"),
        ] {
            let mut response = status_code(200).append_header("x-goog-generation", "1");
            if let Some(value) = header {
                response = response.append_header("x-goog-meta-committed", value);
            }
            server.expect(
                Expectation::matching(request::method_path(
                    "GET",
                    "/storage/v1/b/test-bucket/o/object",
                ))
                .respond_with(response.body("payload")),
            );
            assert_eq!(
                download_payload(&client, url, &metrics).await.unwrap(),
                "payload"
            );
            let emitted = emitted(&recorded);
            let counters: Vec<_> = emitted
                .lines()
                .filter(|line| line.starts_with(DOWNLOAD_COMMITTED_METRIC))
                .collect();
            assert_eq!(
                counters,
                [format!(
                    "{DOWNLOAD_COMMITTED_METRIC}:1|c|#committed:{expected}"
                )]
            );
            server.verify_and_clear();
        }

        for response in [
            status_code(404).body("missing"),
            status_code(200)
                .append_header("x-goog-generation", "1")
                .append_header("x-goog-meta-committed", "true")
                .append_header("x-goog-hash", "crc32c=AAAAAA==")
                .body("bad checksum"),
        ] {
            server.expect(Expectation::matching(request::method("GET")).respond_with(response));
            assert!(download_payload(&client, url, &metrics).await.is_err());
            assert!(!emitted(&recorded).contains(DOWNLOAD_COMMITTED_METRIC));
            server.verify_and_clear();
        }
    }

    /// Stub to record delete_object
    #[derive(Debug, Default)]
    struct RecordingStub {
        deletes: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl google_cloud_storage::stub::StorageControl for RecordingStub {
        fn delete_object(
            &self,
            req: model::DeleteObjectRequest,
            _options: RequestOptions,
        ) -> impl Future<Output = GcsResult<Response<()>>> + Send {
            self.deletes
                .lock()
                .expect("deletes lock poisoned")
                .push((req.bucket.clone(), req.object.clone()));
            async move { Ok(Response::from(())) }
        }
    }

    #[derive(Debug, Default)]
    struct FailingStub;

    impl google_cloud_storage::stub::StorageControl for FailingStub {
        async fn delete_object(
            &self,
            _req: model::DeleteObjectRequest,
            _options: RequestOptions,
        ) -> GcsResult<Response<()>> {
            Err(Error::service(Status::default().set_code(Code::Internal)))
        }
    }

    #[actix_rt::test]
    async fn delete_payload_issues_delete_for_parsed_url() {
        let deletes = Arc::new(Mutex::new(Vec::new()));
        let client = StorageControl::from_stub(RecordingStub {
            deletes: deletes.clone(),
        });

        delete_payload(
            &client,
            "gs://test-bucket/uid/bookmarks/bid/uuid",
            &Metrics::noop(),
            CleanupHandler::PutBso,
        )
        .await
        .expect("delete_payload should succeed");

        let recorded = deletes.lock().unwrap();
        assert_eq!(
            &*recorded,
            &[(
                "projects/_/buckets/test-bucket".to_owned(),
                "uid/bookmarks/bid/uuid".to_owned(),
            )],
        );
    }

    #[actix_rt::test]
    async fn delete_payload_counts_a_success() {
        let client = StorageControl::from_stub(RecordingStub::default());
        let (metrics, recorded) = recording_metrics();

        delete_payload(
            &client,
            "gs://test-bucket/uid/bookmarks/bid/uuid",
            &metrics,
            CleanupHandler::PutBso,
        )
        .await
        .expect("delete_payload should succeed");

        let emitted = emitted(&recorded);
        assert!(
            emitted.contains(CLEANUP_METRIC)
                && emitted.contains("result:success")
                && emitted.contains("handler:put_bso"),
            "unexpected cleanup metric: {emitted}"
        );
    }

    #[actix_rt::test]
    async fn delete_payload_surfaces_delete_error() {
        let client = StorageControl::from_stub(FailingStub);

        let result = delete_payload(
            &client,
            "gs://test-bucket/uid/bookmarks/bid/uuid",
            &Metrics::noop(),
            CleanupHandler::PutBso,
        )
        .await;

        assert!(
            result.is_err(),
            "a failed GCS delete should surface as an error"
        );
    }

    #[actix_rt::test]
    async fn delete_payload_counts_a_gcs_failure() {
        let client = StorageControl::from_stub(FailingStub);
        let (metrics, recorded) = recording_metrics();

        delete_payload(
            &client,
            "gs://test-bucket/uid/bookmarks/bid/uuid",
            &metrics,
            CleanupHandler::PostCollection,
        )
        .await
        .expect_err("a failed GCS delete should surface as an error");

        let emitted = emitted(&recorded);
        assert!(
            emitted.contains(CLEANUP_METRIC)
                && emitted.contains("result:failure")
                && emitted.contains("reason:gcs_error")
                && emitted.contains("handler:post_collection"),
            "unexpected cleanup metric: {emitted}"
        );
    }

    #[actix_rt::test]
    async fn delete_payload_counts_an_unparseable_url() {
        let deletes = Arc::new(Mutex::new(Vec::new()));
        let client = StorageControl::from_stub(RecordingStub {
            deletes: deletes.clone(),
        });
        let (metrics, recorded) = recording_metrics();

        delete_payload(&client, "not-a-gs-url", &metrics, CleanupHandler::PutBso)
            .await
            .expect_err("an unparseable URL should surface as an error");

        assert!(
            deletes.lock().unwrap().is_empty(),
            "no delete should be issued for an unparseable URL"
        );
        let emitted = emitted(&recorded);
        assert!(
            emitted.contains(CLEANUP_METRIC)
                && emitted.contains("result:failure")
                && emitted.contains("reason:invalid_url"),
            "unexpected cleanup metric: {emitted}"
        );
    }

    #[test]
    fn reattach_results_to_correct_slots() {
        let mut items: Vec<Option<String>> = vec![None, None, None, None];
        let results = vec![
            (2, "two".to_owned()),
            (0, "zero".to_owned()),
            (3, "three".to_owned()),
            (1, "one".to_owned()),
        ];
        reattach_by_index(&mut items, results, |slot, payload| *slot = Some(payload));
        assert_eq!(
            items,
            vec![
                Some("zero".to_owned()),
                Some("one".to_owned()),
                Some("two".to_owned()),
                Some("three".to_owned()),
            ]
        );
    }

    #[test]
    fn reattach_only_indexed_slots() {
        let mut items = vec![
            "keep-0".to_owned(),
            "keep-1".to_owned(),
            "keep-2".to_owned(),
        ];
        let results = vec![(1, "replaced-1".to_owned())];
        reattach_by_index(&mut items, results, |slot, v| *slot = v);
        assert_eq!(
            items,
            vec![
                "keep-0".to_owned(),
                "replaced-1".to_owned(),
                "keep-2".to_owned(),
            ]
        );
    }

    #[test]
    fn reattach_empty_results_is_noop() {
        let mut items = vec![1, 2, 3];
        reattach_by_index(&mut items, Vec::<(usize, i32)>::new(), |slot, v| *slot = v);
        assert_eq!(items, vec![1, 2, 3]);
    }

    #[test]
    fn record_op_tags_success() {
        let (metrics, recorded) = recording_metrics();

        record_op(&metrics, UPLOAD_METRIC, Duration::from_millis(42), true);

        let emitted = emitted(&recorded);
        assert!(
            emitted.contains("storage.gcs.payload.upload:42|ms"),
            "expected a 42ms upload timing, got: {emitted}"
        );
        assert!(
            emitted.contains("result:success"),
            "expected result:success, got: {emitted}"
        );
    }

    #[test]
    fn record_op_tags_error() {
        let (metrics, recorded) = recording_metrics();

        record_op(&metrics, DOWNLOAD_METRIC, Duration::from_millis(7), false);

        let emitted = emitted(&recorded);
        assert!(
            emitted.contains("storage.gcs.payload.download:7|ms"),
            "expected a 7ms download timing, got: {emitted}"
        );
        assert!(
            emitted.contains("result:error"),
            "expected result:error, got: {emitted}"
        );
    }

    #[test]
    fn record_batch_carries_op_and_handler() {
        let (metrics, recorded) = recording_metrics();

        record_batch(
            &metrics,
            OP_DOWNLOAD,
            "get_collection",
            Duration::from_millis(115),
            true,
        );

        let emitted = emitted(&recorded);
        assert!(
            emitted.contains("storage.gcs.payload.batch:115|ms"),
            "expected a 115ms batch timing, got: {emitted}"
        );
        assert!(
            emitted.contains("op:download"),
            "expected op:download, got: {emitted}"
        );
        assert!(
            emitted.contains("handler:get_collection"),
            "expected handler:get_collection, got: {emitted}"
        );
        assert!(
            emitted.contains("result:success"),
            "expected result:success, got: {emitted}"
        );
    }

    #[test]
    fn record_batch_marks_an_abandoned_batch() {
        // A failed batch stops early, so its time is not comparable to a
        // completed one and must be separable from it.
        let (metrics, recorded) = recording_metrics();

        record_batch(
            &metrics,
            OP_UPLOAD,
            "post_collection",
            Duration::from_millis(9),
            false,
        );

        let emitted = emitted(&recorded);
        assert!(
            emitted.contains("storage.gcs.payload.batch:9|ms"),
            "expected a 9ms batch timing, got: {emitted}"
        );
        assert!(
            emitted.contains("result:error"),
            "expected result:error, got: {emitted}"
        );
    }

    #[test]
    fn sub_millisecond_op_records_zero_not_nothing() {
        // A fast local/emulator round trip truncates to 0ms. The line must
        // still be sent, so the timer's count stays an accurate op count.
        let (metrics, recorded) = recording_metrics();

        record_op(&metrics, UPLOAD_METRIC, Duration::from_micros(400), true);

        assert!(
            emitted(&recorded).contains("storage.gcs.payload.upload:0|ms"),
            "a sub-millisecond op must still emit a timing"
        );
    }

    #[test]
    fn record_size_is_a_histogram_tagged_by_op() {
        let (metrics, recorded) = recording_metrics();

        record_size(&metrics, OP_UPLOAD, 10_485_760);

        let emitted = emitted(&recorded);
        // `|h`, not `|ms` or `|c`: the aggregator derives percentiles from a
        // histogram, which is the point of tracking size distribution.
        assert!(
            emitted.contains("storage.gcs.payload.size:10485760|h"),
            "expected a size histogram in bytes, got: {emitted}"
        );
        assert!(
            emitted.contains("op:upload"),
            "expected op:upload, got: {emitted}"
        );
    }

    #[test]
    fn record_size_accepts_an_empty_payload() {
        // A zero-length payload is legal and must not be dropped from the
        // distribution, or the low end of the histogram lies.
        let (metrics, recorded) = recording_metrics();

        record_size(&metrics, OP_DOWNLOAD, 0);

        assert!(
            emitted(&recorded).contains("storage.gcs.payload.size:0|h"),
            "a zero-byte payload must still be recorded"
        );
    }

    #[actix_rt::test]
    async fn delete_payload_times_a_success() {
        let client = StorageControl::from_stub(RecordingStub::default());

        let (metrics, recorded) = recording_metrics();

        delete_payload(
            &client,
            "gs://bucket/u/c/b/uuid",
            &metrics,
            CleanupHandler::PutBso,
        )
        .await
        .expect("delete should succeed");

        let emitted = emitted(&recorded);
        assert!(
            emitted.contains("storage.gcs.payload.cleanup.duration:"),
            "expected a cleanup timing, got: {emitted}"
        );
        assert!(
            emitted.contains("result:success"),
            "expected result:success, got: {emitted}"
        );
    }

    #[actix_rt::test]
    async fn delete_payload_times_a_gcs_failure() {
        let client = StorageControl::from_stub(FailingStub);
        let (metrics, recorded) = recording_metrics();

        let _ = delete_payload(
            &client,
            "gs://bucket/u/c/b/uuid",
            &metrics,
            CleanupHandler::PutBso,
        )
        .await;

        let emitted = emitted(&recorded);
        assert!(
            emitted.contains("storage.gcs.payload.cleanup.duration:"),
            "a failed delete is still a round trip and must be timed: {emitted}"
        );
        assert!(
            emitted.contains("result:error"),
            "expected result:error, got: {emitted}"
        );
    }

    #[actix_rt::test]
    async fn delete_payload_does_not_time_an_unparseable_url() {
        // No GCS call is issued, so there is no round trip to report. Timing it
        // would drag the latency toward zero with work that never happened.
        let client = StorageControl::from_stub(RecordingStub::default());
        let (metrics, recorded) = recording_metrics();

        let _ = delete_payload(&client, "not-a-gs-url", &metrics, CleanupHandler::PutBso).await;

        let emitted = emitted(&recorded);
        assert!(
            !emitted.contains("storage.gcs.payload.cleanup.duration"),
            "an unparseable URL must not emit a timing: {emitted}"
        );
        assert!(
            emitted.contains("reason:invalid_url"),
            "the counter should still record the reason: {emitted}"
        );
    }
}
