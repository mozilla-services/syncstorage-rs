//! API Handlers
use std::collections::HashMap;
use std::convert::Into;
use std::thread;
use std::time::{Duration, Instant};

use crate::server::user_agent::{DeviceInfo, get_device_info};
use actix_web::{
    HttpRequest, HttpResponse, HttpResponseBuilder,
    http::{StatusCode, header},
    web::Data,
};
use futures::stream::{self, StreamExt, TryStreamExt};
use serde::Serialize;
use serde_json::{Value, json};
use syncserver_common::{X_LAST_MODIFIED, X_WEAVE_NEXT_OFFSET, X_WEAVE_RECORDS};
use syncstorage_db::{
    Db, DbError, DbErrorIntrospect, params, results,
    results::{CreateBatch, Paginated},
};
use utoipa;

use crate::{
    error::{ApiError, ApiErrorKind},
    server::ServerState,
    tokenserver,
    web::{
        extractors::{
            BsoPutRequest, BsoRequest, CollectionPostRequest, CollectionRequest, EmitApiMetric,
            HeartbeatRequest, MetaRequest, ReplyFormat, TestErrorRequest,
        },
        payload_offload::{
            CleanupHandler, OP_DOWNLOAD, OP_UPLOAD, delete_payload, download_payload,
            offload_bucket, reattach_by_index, record_batch, upload_payload,
        },
        transaction::{BATCH_COMMIT_TRANSACTION_TAG, DbTransactionPool},
    },
};

use glean::server_events::{EventsPing, RequestInfo, SyncstorageGetCollectionsEvent};

pub const ONE_KB: f64 = 1024.0;

#[utoipa::path(
    get,
    path = "/1.5/{uid}/info/collections",
    tag = "syncstorage",
    summary = "Get collection timestamps",
    description = "Returns an object mapping collection names associated with the account to the last-modified time for each collection.",
    params(
        ("uid" = String, Path, description = "User ID")
    ),
    responses(
        (status = 200, description = "Collection timestamps retrieved successfully", content_type = "application/json"),
        (status = 401, description = "Unauthorized"),
    )
)]
pub async fn get_collections(
    meta: MetaRequest,
    db_pool: DbTransactionPool,
    request: HttpRequest,
    state: Data<ServerState>,
) -> Result<HttpResponse, ApiError> {
    db_pool
        .transaction_http(&request, async |db| {
            meta.emit_api_metric("request.get_collections");
            if state.glean_enabled {
                // Values below are be passed to the Glean logic to emit metrics.
                // This is used to measure DAU (Daily Active Use) of Sync.
                let user_agent = request
                    .headers()
                    .get(header::USER_AGENT)
                    .and_then(|header| header.to_str().ok())
                    .unwrap_or("");
                let device_info: DeviceInfo = get_device_info(user_agent);

                state.glean_logger.record_events_ping(
                    &RequestInfo {
                        user_agent: user_agent.to_owned(),
                        ip_address: "".to_owned(),
                    },
                    &EventsPing {
                        syncstorage_device_family: device_info.device_family.to_string(),
                        syncstorage_hashed_device_id: meta.user_id.hashed_device_id.clone(),
                        syncstorage_hashed_fxa_uid: meta.user_id.hashed_fxa_uid.clone(),
                        syncstorage_platform: device_info.platform.to_string(),
                        event: Some(Box::new(SyncstorageGetCollectionsEvent {})),
                    },
                );
            }
            let result = db.get_collection_timestamps(meta.user_id).await?;

            Ok(HttpResponse::build(StatusCode::OK)
                .insert_header((X_WEAVE_RECORDS, result.len().to_string()))
                .json(result))
        })
        .await
}

#[utoipa::path(
    get,
    path = "/1.5/{uid}/info/collection_counts",
    tag = "syncstorage",
    summary = "Get collection counts",
    description = "Returns an object mapping collection names associated with the account to the total number of items (BSOs) in each collection.",
    params(
        ("uid" = String, Path, description = "User ID")
    ),
    responses(
        (status = 200, description = "Collection counts retrieved successfully", content_type = "application/json"),
        (status = 401, description = "Unauthorized"),
    )
)]
pub async fn get_collection_counts(
    meta: MetaRequest,
    db_pool: DbTransactionPool,
    request: HttpRequest,
) -> Result<HttpResponse, ApiError> {
    db_pool
        .transaction_http(&request, async |db| {
            meta.emit_api_metric("request.get_collection_counts");
            let result = db.get_collection_counts(meta.user_id).await?;

            Ok(HttpResponse::build(StatusCode::OK)
                .insert_header((X_WEAVE_RECORDS, result.len().to_string()))
                .json(result))
        })
        .await
}

#[utoipa::path(
    get,
    path = "/1.5/{uid}/info/collection_usage",
    tag = "syncstorage",
    summary = "Get collection usage",
    description = "Returns an object mapping collection names associated with the account to the data volume used for each collection (in KB).",
    params(
        ("uid" = String, Path, description = "User ID")
    ),
    responses(
        (status = 200, description = "Collection usage retrieved successfully", content_type = "application/json"),
        (status = 401, description = "Unauthorized"),
    )
)]
pub async fn get_collection_usage(
    meta: MetaRequest,
    db_pool: DbTransactionPool,
    request: HttpRequest,
) -> Result<HttpResponse, ApiError> {
    db_pool
        .transaction_http(&request, async |db| {
            meta.emit_api_metric("request.get_collection_usage");
            let usage: HashMap<_, _> = db
                .get_collection_usage(meta.user_id)
                .await?
                .into_iter()
                .map(|(coll, size)| (coll, size as f64 / ONE_KB))
                .collect();

            Ok(HttpResponse::build(StatusCode::OK)
                .insert_header((X_WEAVE_RECORDS, usage.len().to_string()))
                .json(usage))
        })
        .await
}

#[utoipa::path(
    get,
    path = "/1.5/{uid}/info/quota",
    tag = "syncstorage",
    summary = "Get quota information",
    description = "Returns a two-item list giving the user's current storage usage and quota (in KB). The second item will be null if the server does not enforce quotas.",
    params(
        ("uid" = String, Path, description = "User ID")
    ),
    responses(
        (status = 200, description = "Quota information retrieved successfully", content_type = "application/json"),
        (status = 401, description = "Unauthorized"),
    )
)]
pub async fn get_quota(
    meta: MetaRequest,
    db_pool: DbTransactionPool,
    request: HttpRequest,
) -> Result<HttpResponse, ApiError> {
    db_pool
        .transaction_http(&request, async |db| {
            meta.emit_api_metric("request.get_quota");
            let usage = db.get_storage_usage(meta.user_id).await?;
            Ok(HttpResponse::Ok().json(vec![Some(usage as f64 / ONE_KB), None]))
        })
        .await
}

#[utoipa::path(
    delete,
    path = "/1.5/{uid}/storage",
    tag = "syncstorage",
    summary = "Delete all user data",
    description = "Deletes all data for the user. Returns the timestamp of when deletion occurred.  This URL is provided for backwards compatibility; new clients should use DELETE https://<endpoint-url>",
    params(
        ("uid" = String, Path, description = "User ID")
    ),
    responses(
        (status = 200, description = "All data deleted successfully", content_type = "application/json"),
        (status = 401, description = "Unauthorized"),
    )
)]
pub async fn delete_all(
    meta: MetaRequest,
    db_pool: DbTransactionPool,
    request: HttpRequest,
) -> Result<HttpResponse, ApiError> {
    db_pool
        .transaction_http(&request, async |db| {
            meta.emit_api_metric("request.delete_all");
            Ok(HttpResponse::Ok().json(db.delete_storage(meta.user_id).await?))
        })
        .await
}

#[utoipa::path(
    delete,
    path = "/1.5/{uid}/storage/{collection}",
    tag = "syncstorage",
    summary = "Delete a collection or BSO(s) within collection",
    description = "Deletes an entire collection or specific BSOs within a collection if IDs are specified. When confirmation is enabled, deleting an entire collection other than tabs requires the X-Confirm-Delete: 1 header. If required confirmation is missing, the server leaves the collection unchanged and returns HTTP 200 with the existing storage timestamp.",
    params(
        ("uid" = String, Path, description = "User ID"),
        ("collection" = String, Path, description = "Collection name"),
        ("ids" = String, Query, description = "BSO ID(s). A comma-separated list of ids to delete (max 100)"),
        ("X-Confirm-Delete" = Option<String>, Header, description = "Send this header once with the value 1 to confirm deletion of an entire collection when confirmation is enabled."),
    ),
    responses(
        (status = 200, description = "Deletion completed or ignored; returns a numeric storage timestamp", content_type = "application/json"),
        (status = 401, description = "Unauthorized"),
    )
)]
pub async fn delete_collection(
    coll: CollectionRequest,
    db_pool: DbTransactionPool,
    request: HttpRequest,
    state: Data<ServerState>,
) -> Result<HttpResponse, ApiError> {
    let confirmed = request
        .headers()
        .get("x-confirm-delete")
        .is_some_and(|value| value.as_bytes() == b"1");
    // Tabs are per-device records, so clients may still delete the whole collection.
    let ignore_delete = state.require_collection_delete_confirmation
        && coll.query.ids.is_none()
        && !confirmed
        && coll.collection != "tabs";
    let db_pool = if ignore_delete {
        db_pool.with_read_only_transaction()
    } else {
        db_pool
    };

    db_pool
        .transaction_http(&request, async |db| {
            if ignore_delete {
                coll.emit_api_metric("request.delete_collection");
                coll.emit_api_metric("request.delete_collection_ignored");
                return Ok(HttpResponse::Ok().json(db.get_storage_timestamp(coll.user_id).await?));
            }

            let delete_bsos = coll.query.ids.is_some();
            let timestamp = if let Some(ids) = &coll.query.ids {
                coll.emit_api_metric("request.delete_bsos");
                db.delete_bsos(params::DeleteBsos {
                    user_id: coll.user_id.clone(),
                    collection: coll.collection.clone(),
                    ids: ids.clone(),
                })
                .await
            } else {
                coll.emit_api_metric("request.delete_collection");
                db.delete_collection(params::DeleteCollection {
                    user_id: coll.user_id.clone(),
                    collection: coll.collection.clone(),
                })
                .await
            };

            let timestamp = match timestamp {
                Ok(timestamp) => timestamp,
                Err(e) => {
                    if e.is_collection_not_found() || e.is_bso_not_found() {
                        db.get_storage_timestamp(coll.user_id).await?
                    } else {
                        return Err(e.into());
                    }
                }
            };

            let mut resp = HttpResponse::Ok();
            if delete_bsos {
                resp.insert_header((X_LAST_MODIFIED, timestamp.as_header()));
            }
            Ok(resp.json(timestamp))
        })
        .await
}

#[utoipa::path(
    get,
    path = "/1.5/{uid}/storage/{collection}",
    tag = "syncstorage",
    summary = "Get BSOs from a collection",
    description = "Returns a list of BSO objects from the specified collection. Supports filtering, sorting, and pagination via query parameters.",
    params(
        ("uid" = String, Path, description = "User ID"),
        ("collection" = String, Path, description = "Collection name"),
        ("ids" = Option<String>, Query, description = "Comma-separated list of BSO IDs to return (max 100)"),
        ("newer" = Option<f64>, Query, description = "Return only items with modified time strictly greater than this timestamp (ms since epoch)"),
        ("older" = Option<f64>, Query, description = "Return only items with modified time strictly smaller than this timestamp (ms since epoch)"),
        ("full" = Option<bool>, Query, description = "If present, return full BSO objects rather than just IDs"),
        ("limit" = Option<i64>, Query, description = "Return at most this many objects. If more match, returns X-Weave-Next-Offset header"),
        ("offset" = Option<String>, Query, description = "String token from a previous X-Weave-Next-Offset header for pagination"),
        ("sort" = Option<String>, Query, description = "Sort order: 'newest' (by last-modified, largest first), 'oldest' (by last-modified, smallest first), or 'index' (by sortindex, highest weight first)")
    ),
    responses(
        (status = 200, description = "BSOs retrieved successfully", content_type = "application/json"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Collection not found"),
    )
)]
pub async fn get_collection(
    coll: CollectionRequest,
    db_pool: DbTransactionPool,
    state: Data<ServerState>,
    request: HttpRequest,
) -> Result<HttpResponse, ApiError> {
    let params = params::GetBsos {
        user_id: coll.user_id.clone(),
        newer: coll.query.newer,
        older: coll.query.older,
        sort: coll.query.sort,
        limit: coll.query.limit,
        offset: coll.query.offset,
        ids: coll.query.ids.clone().unwrap_or_default(),
        full: coll.query.full,
        collection: coll.collection.clone(),
    };

    if !coll.query.full {
        return db_pool
            .transaction_http(&request, async |db| {
                coll.emit_api_metric("request.get_collection");
                // Changed to be a Paginated list of BSOs, need to extract IDs from them.
                let ids = handle_not_found(db.get_bso_ids(params).await)?;
                Ok(finish_get_collection(&coll, ids).await)
            })
            .await;
    }

    // Full BSOs may carry payload_link entries that need to be resolved
    // against GCS once the DB transaction has closed
    db_pool
        .transaction_http_then(
            &request,
            async |db| {
                coll.emit_api_metric("request.get_collection");
                handle_not_found(db.get_bsos(params).await).map_err(Into::into)
            },
            async |mut bsos: Paginated<results::GetBso>| {
                let links: Vec<(usize, String)> = bsos
                    .items
                    .iter_mut()
                    .enumerate()
                    .filter_map(|(i, bso)| bso.payload_link.take().map(|link| (i, link)))
                    .collect();

                if !links.is_empty() {
                    let client = state.gcs_client()?;
                    let metrics = coll.metrics.clone();
                    let started = Instant::now();
                    let downloaded = stream::iter(links)
                        .map(|(i, link)| {
                            let client = client.clone();
                            let metrics = metrics.clone();
                            async move {
                                download_payload(&client, &link, &metrics)
                                    .await
                                    .map(|p| (i, p))
                            }
                        })
                        .buffer_unordered(state.gcs_payload_max_concurrency.get())
                        .try_collect::<Vec<_>>()
                        .await;
                    // Recorded before the `?`, so an abandoned batch still
                    // reports the time it spent.
                    record_batch(
                        &metrics,
                        OP_DOWNLOAD,
                        "get_collection",
                        started.elapsed(),
                        downloaded.is_ok(),
                    );
                    let payloads = downloaded?;

                    reattach_by_index(&mut bsos.items, payloads, |bso, payload| {
                        bso.payload = payload
                    });
                }
                Ok(finish_get_collection(&coll, bsos).await)
            },
        )
        .await
}

fn handle_not_found<T>(result: Result<Paginated<T>, DbError>) -> Result<Paginated<T>, DbError>
where
    T: Serialize + Default + 'static,
{
    if let Err(e) = &result
        && e.is_collection_not_found()
    {
        Ok(Paginated::default())
    } else {
        result
    }
}

async fn finish_get_collection<T>(coll: &CollectionRequest, result: Paginated<T>) -> HttpResponse
where
    T: Serialize + Default + 'static,
{
    let mut builder = HttpResponse::build(StatusCode::OK);
    let resp = builder.insert_header((X_WEAVE_RECORDS, result.items.len().to_string()));

    if let Some(offset) = result.offset {
        resp.insert_header((X_WEAVE_NEXT_OFFSET, offset));
    }

    match coll.reply {
        ReplyFormat::Json => resp.json(result.items),
        ReplyFormat::Newlines => {
            let items: String = result
                .items
                .into_iter()
                .map(|v| serde_json::to_string(&v).unwrap_or_else(|_| "".to_string()))
                .filter(|v| !v.is_empty())
                .map(|v| v.replace('\n', "\\u000a") + "\n")
                .collect();

            resp.insert_header(("Content-Type", "application/newlines"))
                .insert_header(("Content-Length", format!("{}", items.len())))
                .body(items)
        }
    }
}

#[utoipa::path(
    post,
    path = "/1.5/{uid}/storage/{collection}",
    tag = "syncstorage",
    summary = "Add or update BSOs in a collection",
    description = "Adds or updates multiple BSOs in a collection. Supports batch operations.",
    params(
        ("uid" = String, Path, description = "User ID"),
        ("collection" = String, Path, description = "Collection name")
    ),
    responses(
        (status = 200, description = "BSOs added/updated successfully", content_type = "application/json"),
        (status = 401, description = "Unauthorized"),
        (status = 413, description = "Payload too large"),
    )
)]
pub async fn post_collection(
    mut coll: CollectionPostRequest,
    db_pool: DbTransactionPool,
    state: Data<ServerState>,
    request: HttpRequest,
) -> Result<HttpResponse, ApiError> {
    // Pre-transaction: for collections opted into GCS offload, upload each
    // payload and record its URL on the BatchBsoBody so the eventual
    // PostCollectionBso / batch staging row carries the link. The inline
    // payload is cleared.
    //
    // This also covers the batched path: post_collection_batch reads from
    // `coll.bsos.valid` once the transaction is open, by which point each
    // entry's payload/payload_link have already been swapped.

    // Cloned up front: `coll` is moved into the transaction closure below, but
    // the GCS cleanup after it needs to emit metrics.
    let metrics = coll.metrics.clone();
    let mut offload_urls: Vec<String> = Vec::new();
    if let Some(bucket) = offload_bucket(&state, &coll.collection) {
        // Take the payloads for concurrent uploads, with index to bind the payload url back to the
        // bso. The upload step needs the bso id so it can write it to the gcs object metadata.
        let pending: Vec<(usize, String, String)> = coll
            .bsos
            .valid
            .iter_mut()
            .enumerate()
            .filter_map(|(i, bso)| {
                let id = bso.id.clone();
                bso.payload.take().map(|p| (i, id, p))
            })
            .collect();

        if !pending.is_empty() {
            let client = state.gcs_client()?;
            let user_id = &coll.user_id;
            let collection_id = state
                .db_pool
                .resolve_collection_id(&coll.collection)
                .await?;
            // fail-fast on first failure uploads; successful, orphaned uploads rely on GCS lifecyle
            // policy for clean-up.
            // The payload's byte length is recorded alongside its URL: once the
            // payload lives in GCS the row's own payload column is NULL, so its
            // size is only knowable here.
            let started = Instant::now();
            let uploaded = stream::iter(pending)
                .map(|(i, bso_id, payload)| {
                    let client = client.clone();
                    let metrics = metrics.clone();
                    let payload_size = payload.len() as i64;
                    async move {
                        upload_payload(
                            &client,
                            bucket,
                            user_id,
                            collection_id,
                            &bso_id,
                            payload,
                            &metrics,
                        )
                        .await
                        .map(|url| (i, (url, payload_size)))
                    }
                })
                .buffer_unordered(state.gcs_payload_max_concurrency.get())
                .try_collect::<Vec<_>>()
                .await;
            // Recorded before the `?`, so a fail-fast batch still reports the time
            // it spent before giving up.
            record_batch(
                &metrics,
                OP_UPLOAD,
                "post_collection",
                started.elapsed(),
                uploaded.is_ok(),
            );
            let uploads = uploaded?;

            // Track uploaded URLs so they can be cleaned up from GCS if the DB
            // transaction below fails.
            offload_urls.extend(uploads.iter().map(|(_, (url, _))| url.clone()));

            reattach_by_index(&mut coll.bsos.valid, uploads, |bso, (url, payload_size)| {
                bso.payload_link = Some(url);
                bso.payload_size = Some(payload_size);
            });
        }
    }

    // Tag the transaction as a batch commit so Spanner records it on the change
    // stream and the payload-link reconciler can tell a commit handoff from a
    // genuine batch_bsos removal. No-op on non-Spanner backends, and harmless on
    // the non-batch fallthrough. See STOR-668.
    let db_pool = if coll.batch.as_ref().is_some_and(|batch| batch.commit) {
        db_pool.with_transaction_tag(BATCH_COMMIT_TRANSACTION_TAG)
    } else {
        db_pool
    };

    let resp = db_pool
        .transaction_http(&request, async |db| {
            coll.emit_api_metric("request.post_collection");
            trace!("Collection: Post");

            // batches are a conceptual, singular update, so we should handle
            // them separately.
            if let Some(ref batch) = coll.batch {
                // Optimization: specifying ?batch=true&commit=true
                // (batch.id.is_none() && batch.commit) is equivalent to a
                // simpler post_bsos call. Fallthrough in that case, instead of
                // incurring post_collection_batch's overhead
                if !(batch.id.is_none() && batch.commit) {
                    return post_collection_batch(coll, db).await;
                }
            }

            let (success_ids, bsos): (Vec<_>, Vec<_>) = coll
                .bsos
                .valid
                .into_iter()
                .map(|x| (x.id.clone(), x.into()))
                .unzip();

            let modified = db
                .post_bsos(params::PostBsos {
                    user_id: coll.user_id,
                    collection: coll.collection,
                    bsos,
                    for_batch: false,
                })
                .await?;

            Ok(HttpResponse::build(StatusCode::OK)
                .insert_header((X_LAST_MODIFIED, modified.as_header()))
                .json(json!({
                    "modified": modified,
                    "success": success_ids,
                    "failed": coll.bsos.invalid,
                })))
        })
        .await;

    // The control client is always present here: both GCS clients are built
    // together at startup when a payload bucket is configured, and the upload
    // above already required the other one.
    if resp.is_err()
        && !offload_urls.is_empty()
        && let Ok(client) = state.gcs_control_client()
    {
        for url in offload_urls {
            let _ = delete_payload(client, &url, &metrics, CleanupHandler::PostCollection).await;
        }
    }

    resp
}

// Append additional collection items into the given Batch, optionally commiting
// the entire, accumulated if the `commit` flag is set.
pub async fn post_collection_batch(
    coll: CollectionPostRequest,
    db: &mut dyn Db<Error = DbError>,
) -> Result<HttpResponse, ApiError> {
    coll.emit_api_metric("request.post_collection_batch");
    trace!("Batch: Post collection batch");
    // Bail early if we have nonsensical arguments
    // TODO: issue932 may make these multi-level transforms easier
    let breq = coll
        .batch
        .clone()
        .ok_or_else(|| -> ApiError { ApiErrorKind::Db(DbError::batch_not_found()).into() })?;

    let new_batch = if let Some(id) = breq.id.clone() {
        trace!("Batch: Validating {}", &id);
        // Validate the batch before attempting a full append (for efficiency)
        let is_valid = db
            .validate_batch(params::ValidateBatch {
                user_id: coll.user_id.clone(),
                collection: coll.collection.clone(),
                id: id.clone(),
            })
            .await?;

        if is_valid {
            let usage = db
                .get_quota_usage(params::GetQuotaUsage {
                    user_id: coll.user_id.clone(),
                    collection: coll.collection.clone(),
                })
                .await?;
            CreateBatch {
                id: id.clone(),
                size: if coll.quota_enabled {
                    Some(usage.total_bytes)
                } else {
                    None
                },
            }
        } else {
            return Err(ApiErrorKind::Db(DbError::batch_not_found()).into());
        }
    } else {
        trace!("Batch: Creating new batch");
        db.create_batch(params::CreateBatch {
            user_id: coll.user_id.clone(),
            collection: coll.collection.clone(),
            bsos: vec![],
        })
        .await?
    };

    let user_id = coll.user_id.clone();
    let collection = coll.collection.clone();

    let mut success = vec![];
    let mut failed = coll.bsos.invalid;
    let bso_ids: Vec<_> = coll.bsos.valid.iter().map(|bso| bso.id.clone()).collect();

    let mut resp: Value = json!({});

    macro_rules! handle_result {
        // collect up the successful and failed bso_ids into a response.
        ( $r: expr) => {
            match $r {
                Ok(_) => success.extend(bso_ids.clone()),
                Err(e) if e.is_conflict() || e.is_quota() => return Err(e.into()),
                _ => failed.extend(
                    bso_ids
                        .clone()
                        .into_iter()
                        .map(|id| (id, "db error".to_owned())),
                ),
            };
        };
    }

    // If we're not committing the current set of records yet.
    if !breq.commit {
        // and there are bsos included in this message.
        if !coll.bsos.valid.is_empty() {
            // Append the data to the requested batch.
            let result = {
                trace!("Batch: Appending to {}", &new_batch.id);
                db.append_to_batch(params::AppendToBatch {
                    user_id: coll.user_id.clone(),
                    collection: coll.collection.clone(),
                    batch: new_batch.clone(),
                    bsos: coll.bsos.valid.into_iter().map(From::from).collect(),
                })
                .await
            };
            handle_result!(result);
        }

        // Return the batch append response without committing the current
        // batch to the BSO table.
        resp["success"] = json!(success);
        resp["failed"] = json!(failed);

        resp["batch"] = json!(&new_batch.id);
        return Ok(HttpResponse::Accepted().json(resp));
    }

    // We've been asked to commit the accumulated data, so get to it!
    let batch = db
        .get_batch(params::GetBatch {
            user_id: user_id.clone(),
            collection: collection.clone(),
            id: new_batch.id,
        })
        .await?;

    // TODO: validate *actual* sizes of the batch items
    // (max_total_records, max_total_bytes)
    //
    // First, write the pending batch BSO data into the BSO table.
    let modified = if let Some(batch) = batch {
        db.commit_batch(params::CommitBatch {
            user_id: user_id.clone(),
            collection: collection.clone(),
            batch,
        })
        .await?
    } else {
        return Err(ApiErrorKind::Db(DbError::batch_not_found()).into());
    };

    // Then, write the BSOs contained in the commit request into the BSO table.
    // (This presumes that the BSOs contained in the final "commit" message are
    // newer, and thus more "correct", than any prior BSO info that may have been
    // included in the prior batch creation messages. The client shouldn't really
    // be including BSOs with the commit message, however it does and we should
    // handle that case.)
    if !coll.bsos.valid.is_empty() {
        trace!("Batch: writing commit message bsos");
        let result = db
            .post_bsos(params::PostBsos {
                user_id: coll.user_id.clone(),
                collection: coll.collection.clone(),
                bsos: coll
                    .bsos
                    .valid
                    .into_iter()
                    .map(|batch_bso| params::PostCollectionBso {
                        id: batch_bso.id,
                        sortindex: batch_bso.sortindex,
                        payload: batch_bso.payload,
                        payload_link: batch_bso.payload_link,
                        payload_size: batch_bso.payload_size,
                        ttl: batch_bso.ttl,
                    })
                    .collect(),
                for_batch: false,
            })
            .await
            .map(|_| ());

        handle_result!(result);
    }

    // Always return success, failed, & modified
    resp["success"] = json!(success);
    resp["failed"] = json!(failed);
    resp["modified"] = json!(modified);
    trace!("Batch: Returning result: {}", &resp);
    Ok(HttpResponse::build(StatusCode::OK)
        .insert_header((X_LAST_MODIFIED, modified.as_header()))
        .json(resp))
}

#[utoipa::path(
    delete,
    path = "/1.5/{uid}/storage/{collection}/{bso_id}",
    tag = "syncstorage",
    summary = "Delete a specific BSO",
    description = "Deletes a single Basic Storage Object from the specified collection.",
    params(
        ("uid" = String, Path, description = "User ID"),
        ("collection" = String, Path, description = "Collection name"),
        ("bso_id" = String, Path, description = "BSO ID")
    ),
    responses(
        (status = 200, description = "BSO deleted successfully", content_type = "application/json"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "BSO not found"),
    )
)]
pub async fn delete_bso(
    bso_req: BsoRequest,
    db_pool: DbTransactionPool,
    request: HttpRequest,
) -> Result<HttpResponse, ApiError> {
    db_pool
        .transaction_http(&request, async |db| {
            bso_req.emit_api_metric("request.delete_bso");
            let result = db
                .delete_bso(params::DeleteBso {
                    user_id: bso_req.user_id,
                    collection: bso_req.collection,
                    id: bso_req.bso,
                })
                .await?;
            Ok(HttpResponse::Ok().json(json!({ "modified": result })))
        })
        .await
}

#[utoipa::path(
    get,
    path = "/1.5/{uid}/storage/{collection}/{bso_id}",
    tag = "syncstorage",
    summary = "Get a specific BSO",
    description = "Retrieves a single Basic Storage Object from the specified collection.",
    params(
        ("uid" = String, Path, description = "User ID"),
        ("collection" = String, Path, description = "Collection name"),
        ("bso_id" = String, Path, description = "Basic Storage Object ID")
    ),
    responses(
        (status = 200, description = "BSO retrieved successfully", content_type = "application/json"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "BSO not found"),
    )
)]
pub async fn get_bso(
    bso_req: BsoRequest,
    db_pool: DbTransactionPool,
    state: Data<ServerState>,
    request: HttpRequest,
) -> Result<HttpResponse, ApiError> {
    // Cloned up front: `bso_req` is moved into the transaction closure below,
    // but the GCS download after it needs to emit metrics.
    let metrics = bso_req.metrics.clone();
    db_pool
        .transaction_http_then(
            &request,
            async |db| {
                bso_req.emit_api_metric("request.get_bso");
                db.get_bso(params::GetBso {
                    user_id: bso_req.user_id,
                    collection: bso_req.collection,
                    id: bso_req.bso,
                })
                .await
                .map_err(Into::into)
            },
            async |mut maybe_bso: Option<results::GetBso>| {
                if let Some(ref mut bso) = maybe_bso
                    && let Some(link) = bso.payload_link.take()
                {
                    bso.payload = download_payload(state.gcs_client()?, &link, &metrics).await?;
                }
                Ok(maybe_bso.map_or_else(
                    || HttpResponse::NotFound().finish(),
                    |b| HttpResponse::Ok().json(b),
                ))
            },
        )
        .await
}

#[utoipa::path(
    put,
    path = "/1.5/{uid}/storage/{collection}/{bso_id}",
    tag = "syncstorage",
    summary = "Create or update a specific BSO",
    description = "Creates or updates a single BSO in the specified collection. The request body must be a JSON object containing new data for the BSO.",
    params(
        ("uid" = String, Path, description = "User ID"),
        ("collection" = String, Path, description = "Collection name"),
        ("bso_id" = String, Path, description = "BSO ID")
    ),
    responses(
        (status = 200, description = "BSO created/updated successfully", content_type = "application/json"),
        (status = 401, description = "Unauthorized"),
        (status = 413, description = "Payload too large"),
    )
)]
pub async fn put_bso(
    mut bso_req: BsoPutRequest,
    db_pool: DbTransactionPool,
    state: Data<ServerState>,
    request: HttpRequest,
) -> Result<HttpResponse, ApiError> {
    // Cloned up front: `bso_req` is moved into the transaction closure below,
    // but the GCS cleanup after it needs to emit metrics.
    let metrics = bso_req.metrics.clone();
    let mut payload_link = None;
    let mut payload_size = None;
    if let Some(bucket) = offload_bucket(&state, &bso_req.collection)
        && let Some(payload) = bso_req.body.payload.take()
    {
        // Recorded before the upload consumes the payload: the row's payload
        // column is NULL once offloaded, so its size is only knowable here.
        payload_size = Some(payload.len() as i64);
        let collection_id = state
            .db_pool
            .resolve_collection_id(&bso_req.collection)
            .await?;
        let url = upload_payload(
            state.gcs_client()?,
            bucket,
            &bso_req.user_id,
            collection_id,
            &bso_req.bso,
            payload,
            &metrics,
        )
        .await?;
        // payload was taken above; leave it None so only payload_link is set.
        payload_link = Some(url);
    }

    let resp = db_pool
        .transaction_http(&request, async |db| {
            bso_req.emit_api_metric("request.put_bso");
            let result = db
                .put_bso(params::PutBso {
                    user_id: bso_req.user_id,
                    collection: bso_req.collection,
                    id: bso_req.bso,
                    sortindex: bso_req.body.sortindex,
                    payload: bso_req.body.payload,
                    payload_link: payload_link.clone(),
                    payload_size,
                    ttl: bso_req.body.ttl,
                })
                .await?;

            Ok(HttpResponse::build(StatusCode::OK)
                .insert_header((X_LAST_MODIFIED, result.as_header()))
                .json(result))
        })
        .await;

    // The control client is always present here, see post_collection above.
    if resp.is_err()
        && let Some(gcs_url) = &payload_link
        && let Ok(client) = state.gcs_control_client()
    {
        let _ = delete_payload(client, gcs_url, &metrics, CleanupHandler::PutBso).await;
    }
    resp
}

#[utoipa::path(
    get,
    path = "/1.5/{uid}/info/configuration",
    tag = "syncstorage",
    summary = "Get server configuration",
    description = "Returns a JSON object with the server's enforced limits for storage requests.",
    params(
        ("uid" = String, Path, description = "User ID")
    ),
    responses(
        (status = 200, description = "Configuration retrieved successfully", content_type = "application/json"),
    )
)]
pub async fn get_configuration(state: Data<ServerState>) -> HttpResponse {
    // With no DbConnection (via a `transaction_http` call) needed here, we
    // miss out on a couple things it does:
    // 1. Ensuring an X-Last-Modified (always 0.00) is returned
    // 2. Handling precondition checks
    // The precondition checks don't make sense against hardcoded to the
    // service limits data + a 0.00 timestamp, so just ensure #1 is handled
    HttpResponse::Ok()
        .insert_header((X_LAST_MODIFIED, "0.00"))
        .content_type("application/json")
        .body(state.limits_json.clone())
}

/** Returns a status message indicating the state of the current server
 *
 */
#[utoipa::path(
    get,
    path = "/__heartbeat__",
    tag = "dockerflow",
    summary = "Service health check",
    description = "Returns health status of the service including database connectivity and quota status. When Tokenserver is enabled in the same service, the response also reports the Tokenserver database as `tokenserver_database`.",
    responses(
        (status = 200, description = "Service is healthy", content_type = "application/json"),
        (status = 503, description = "Service is unhealthy", content_type = "application/json"),
    )
)]
pub async fn heartbeat(hb: HeartbeatRequest, req: HttpRequest) -> Result<HttpResponse, ApiError> {
    let mut checklist = HashMap::new();
    checklist.insert(
        "version".to_owned(),
        Value::String(env!("CARGO_PKG_VERSION").to_owned()),
    );
    let mut db = hb.db_pool.get().await?;

    checklist.insert("quota".to_owned(), serde_json::to_value(hb.quota)?);

    let mut checks = vec![("database", db.check().await.map_err(|e| format!("{:?}", e)))];
    // Return the connection to the pool instead of waiting on the Tokenserver check
    drop(db);
    // The Tokenserver state is registered only when Tokenserver runs in this
    // service.  Its database is then a dependency of this service too.
    if let Some(state) = req.app_data::<Data<tokenserver::ServerState>>() {
        let result = match state.db_pool.get().await {
            Ok(mut db) => tokenserver::handlers::apply_timeout(db.timeout(), db.check()).await,
            Err(e) => Err(e.into()),
        };
        checks.push((
            "tokenserver_database",
            result.map_err(|e| format!("{:?}", e)),
        ));
    }

    let mut status = "Ok";
    let mut http_status = StatusCode::OK;
    for (name, result) in checks {
        match result {
            Ok(true) => {
                checklist.insert(name.to_owned(), Value::from("Ok"));
            }
            Ok(false) => {
                status = "Err";
                checklist.insert(name.to_owned(), Value::from("Err"));
                checklist.insert(
                    format!("{name}_msg"),
                    Value::from("check failed without error"),
                );
            }
            Err(e) => {
                error!("Heartbeat error: {}: {}", name, e);
                status = "Err";
                http_status = StatusCode::SERVICE_UNAVAILABLE;
                checklist.insert(name.to_owned(), Value::from("Unknown"));
            }
        }
    }
    checklist.insert("status".to_owned(), Value::from(status));

    Ok(HttpResponseBuilder::new(http_status).json(checklist))
}

#[utoipa::path(
    get,
    path = "/__lbheartbeat__",
    tag = "dockerflow",
    summary = "Load balancer health check",
    description = "Simplified health check endpoint for load balancers. Returns connection pool metrics.",
    responses(
        (status = 200, description = "Service is available", content_type = "application/json"),
        (status = 500, description = "Service is unavailable", content_type = "application/json"),
    )
)]
pub async fn lbheartbeat(req: HttpRequest) -> Result<HttpResponse, ApiError> {
    let mut resp: HashMap<String, Value> = HashMap::new();

    let state = match req.app_data::<Data<ServerState>>() {
        Some(s) => s,
        None => {
            error!("⚠️ Could not load the app state");
            return Ok(HttpResponse::InternalServerError().finish());
        }
    };

    let deadarc = state.deadman.clone();
    let mut deadman = *deadarc.read().await;
    if matches!(deadman.expiry, Some(expiry) if expiry <= Instant::now()) {
        // We're set to report a failed health check after a certain time (to
        // evict this instance and start a fresh one)
        return Ok(HttpResponseBuilder::new(StatusCode::INTERNAL_SERVER_ERROR).json(resp));
    }

    let db_state = if cfg!(test) {
        use actix_web::http::header::HeaderValue;
        use std::str::FromStr;

        let size = usize::from_str(
            req.headers()
                .get("TEST_CONNECTIONS")
                .unwrap_or(&HeaderValue::from_static("0"))
                .to_str()
                .unwrap_or("0"),
        )
        .unwrap_or_default();
        let available = usize::from_str(
            req.headers()
                .get("TEST_IDLES")
                .unwrap_or(&HeaderValue::from_static("0"))
                .to_str()
                .unwrap_or("0"),
        )
        .unwrap_or_default();
        deadpool::Status {
            max_size: size,
            size,
            available,
            waiting: 0,
        }
    } else {
        state.db_pool.status()
    };

    let active = db_state.size - db_state.available;
    let mut status_code = StatusCode::OK;

    if active >= deadman.max_size as usize && db_state.available == 0 {
        if deadman.clock_start.is_none() {
            deadman.clock_start = Some(Instant::now());
        }
        status_code = StatusCode::INTERNAL_SERVER_ERROR;
    } else if deadman.clock_start.is_some() {
        deadman.clock_start = None
    }
    deadman.previous_count = db_state.available;
    {
        *deadarc.write().await = deadman;
    }
    resp.insert("active_connections".to_string(), Value::from(active));
    resp.insert(
        "idle_connections".to_string(),
        Value::from(db_state.available),
    );
    if let Some(clock) = deadman.clock_start {
        let duration: Duration = Instant::now() - clock;
        resp.insert("duration_ms".to_string(), Value::from(duration.as_millis()));
    };

    Ok(HttpResponseBuilder::new(status_code).json(json!(resp)))
}

// try returning an API error
pub async fn test_error(
    _req: HttpRequest,
    _ter: TestErrorRequest,
) -> Result<HttpResponse, ApiError> {
    // generate an error for sentry.

    // ApiError will call the middleware layer to auto-append the tags.
    error!("Test Error");
    let err = ApiError::from(ApiErrorKind::Internal("Oh Noes!".to_owned()));

    thread::spawn(|| {
        panic!("TestError");
    });

    Err(err)
}
