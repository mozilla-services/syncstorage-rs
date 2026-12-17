use std::collections::HashMap;

use async_trait::async_trait;
use google_cloud_rust_raw::spanner::v1::{
    spanner::{BeginTransactionRequest, CommitRequest, RollbackRequest},
    transaction::{
        TransactionOptions, TransactionOptions_ReadOnly, TransactionOptions_ReadWrite,
        TransactionSelector,
    },
    type_pb::TypeCode,
};
use protobuf::Message;
use syncserver_common::MAX_SPANNER_LOAD_SIZE;
use syncstorage_db_common::{Db, error::DbErrorIntrospect, params, results, util::SyncTimestamp};

use super::{
    CollectionLock, SpannerDb, TOMBSTONE,
    support::{IntoSpannerValue, PAYLOAD_BYTES, as_type, bso_from_row},
};
use crate::{DbResult, error::DbError};

pub(super) const PRETOUCH_TS: &str = "0001-01-01T00:00:00.00Z";

/// `TransactionOptions.exclude_txn_from_change_streams`, field 5 (bool) in
/// google/spanner/v1/transaction.proto.
///
/// google-cloud-rust-raw 0.16.1 was generated from a googleapis snapshot
/// predating the field, so its `TransactionOptions` carries only the `mode`
/// oneof and there's no generated setter. It's written as an unknown varint
/// field instead: rust-protobuf 2.28 round-trips unknown fields verbatim, so
/// it lands on the wire as the real field would. Pinned by
/// `exclude_txn_from_change_streams_is_field_5`.
const EXCLUDE_TXN_FROM_CHANGE_STREAMS_FIELD: u32 = 5;

/// Build the `TransactionOptions` for a [`SpannerDb::_begin`].
///
/// Exclusion only applies to writes: a read-only transaction produces no
/// change records to exclude, and Spanner rejects the flag on one outright.
/// Spanner also ignores the flag unless the change stream declares
/// `allow_txn_exclusion` (see schema.ddl), so a deploy that gets ahead of the
/// DDL is a no-op rather than an error.
fn transaction_options(for_write: bool, exclude_from_change_streams: bool) -> TransactionOptions {
    let mut options = TransactionOptions::new();
    if for_write {
        options.set_read_write(TransactionOptions_ReadWrite::new());
        if exclude_from_change_streams {
            options
                .mut_unknown_fields()
                .add_varint(EXCLUDE_TXN_FROM_CHANGE_STREAMS_FIELD, 1);
        }
    } else {
        options.set_read_only(TransactionOptions_ReadOnly::new());
    }
    options
}

/// The transaction methods as inherent `async fn`s. Their futures are `Send`
/// and the futures of the `Db` trait methods are not. `SpannerDbPool` needs
/// `Send` futures to create a collection in `resolve_collection_id`.
impl SpannerDb {
    pub(crate) async fn _begin(&mut self, for_write: bool) -> DbResult<()> {
        // Spanner records the transaction tag from beginTransaction, so it must
        // be set here for the whole transaction to be tagged. See STOR-668.
        let request_options = self.request_options();
        let options = transaction_options(for_write, self.session.exclude_from_change_streams);
        let spanner = &self.conn;
        let mut req = BeginTransactionRequest::new();
        req.set_session(spanner.session.get_name().to_owned());
        req.set_options(options);
        if let Some(request_options) = request_options {
            req.set_request_options(request_options);
        }
        let mut transaction = spanner
            .client
            .begin_transaction_async_opt(&req, spanner.session_opt()?)?
            .await?;

        let transaction_id = transaction.take_id();
        let mut ts = TransactionSelector::new();
        ts.set_id(transaction_id);
        self.session.transaction = Some(ts);
        if for_write {
            // Set only after begin succeeds. See STOR-658.
            self.session.in_write_transaction = true;
        }

        Ok(())
    }

    pub(crate) async fn _commit(&mut self) -> DbResult<()> {
        if !self.in_write_transaction() {
            // read-only
            return Ok(());
        }

        let request_options = self.request_options();
        if let Some(transaction) = self.get_transaction().await? {
            let spanner = &self.conn;

            let mut req = CommitRequest::new();
            req.set_session(spanner.session.get_name().to_owned());
            req.set_transaction_id(transaction.get_id().to_vec());
            if let Some(request_options) = request_options {
                req.set_request_options(request_options);
            }
            spanner
                .client
                .commit_async_opt(&req, spanner.session_opt()?)?
                .await?;
            Ok(())
        } else {
            Err(DbError::internal("No transaction to commit".to_owned()))
        }
    }

    pub(crate) async fn _rollback(&mut self) -> DbResult<()> {
        if !self.in_write_transaction() {
            // read-only
            return Ok(());
        }

        if let Some(transaction) = self.get_transaction().await? {
            let spanner = &self.conn;

            let mut req = RollbackRequest::new();
            req.set_session(spanner.session.get_name().to_owned());
            req.set_transaction_id(transaction.get_id().to_vec());
            spanner
                .client
                .rollback_async_opt(&req, spanner.session_opt()?)?
                .await?;
            Ok(())
        } else {
            // Unreachable: begin only sets in_write_transaction once it has a
            // transaction. Kept as a sanity check. See STOR-658.
            Err(DbError::internal("No transaction to rollback".to_owned()))
        }
    }
}

#[async_trait(?Send)]
impl Db for SpannerDb {
    fn set_transaction_tag(&mut self, tag: String) {
        // Stored on the session and applied to begin, every execute, and commit
        // (see SpannerDb::request_options) so Spanner records it on the change
        // stream. Must be called before the transaction is opened. See STOR-668.
        self.session.transaction_tag = Some(tag);
    }

    fn set_exclude_from_change_streams(&mut self) {
        // Applied to the TransactionOptions of the write begin below. Must be
        // called before the transaction is opened.
        self.session.exclude_from_change_streams = true;
    }

    async fn lock_for_read(&mut self, params: params::LockCollection) -> DbResult<()> {
        // Begin a transaction
        self.begin(false).await?;

        let collection_id = self
            ._get_collection_id(&params.collection)
            .await
            .or_else(|e| {
                if e.is_collection_not_found() {
                    // If the collection doesn't exist, we still want to start a
                    // transaction so it will continue to not exist.
                    Ok(0)
                } else {
                    Err(e)
                }
            })?;
        // If we already have a read or write lock then it's safe to
        // use it as-is.
        if self
            .session
            .coll_locks
            .contains_key(&(params.user_id.clone(), collection_id))
        {
            return Ok(());
        }

        self.session
            .coll_locks
            .insert((params.user_id, collection_id), CollectionLock::Read);

        Ok(())
    }

    async fn lock_for_write(&mut self, params: params::LockCollection) -> DbResult<()> {
        // Begin a transaction
        self.begin(true).await?;
        let collection_id = self.get_or_create_collection_id(&params.collection).await?;
        if let Some(CollectionLock::Read) = self
            .session
            .coll_locks
            .get(&(params.user_id.clone(), collection_id))
        {
            return Err(DbError::internal(
                "Can't escalate read-lock to write-lock".to_owned(),
            ));
        }
        let (sqlparams, mut sqlparam_types) = params! {
            "fxa_uid" => params.user_id.fxa_uid.clone(),
            "fxa_kid" => params.user_id.fxa_kid.clone(),
            "collection_id" => collection_id,
            "pretouch_ts" => PRETOUCH_TS.to_owned(),
        };
        sqlparam_types.insert("pretouch_ts".to_owned(), as_type(TypeCode::TIMESTAMP));

        let result = self
            .sql(
                "SELECT CURRENT_TIMESTAMP(), modified
                   FROM user_collections
                  WHERE fxa_uid = @fxa_uid
                    AND fxa_kid = @fxa_kid
                    AND collection_id = @collection_id
                    AND modified > @pretouch_ts",
            )
            .await?
            .params(sqlparams)
            .param_types(sqlparam_types)
            .execute(&self.conn)?
            .one_or_none()
            .await?;

        let timestamp = if let Some(result) = result {
            let modified = sync_timestamp_from_rfc3339(result[1].get_string_value())?;
            let now = sync_timestamp_from_rfc3339(result[0].get_string_value())?;
            // Forbid the write if it would not properly incr the modified
            // timestamp
            if modified >= now {
                return Err(DbError::conflict());
            }
            self.session
                .coll_modified_cache
                .insert((params.user_id.clone(), collection_id), modified);
            now
        } else {
            let result = self
                .sql("SELECT CURRENT_TIMESTAMP()")
                .await?
                .execute(&self.conn)?
                .one()
                .await?;
            sync_timestamp_from_rfc3339(result[0].get_string_value())?
        };
        self.session.timestamp = Some(timestamp);

        self.session
            .coll_locks
            .insert((params.user_id, collection_id), CollectionLock::Write);

        Ok(())
    }

    async fn begin(&mut self, for_write: bool) -> DbResult<()> {
        self._begin(for_write).await
    }

    async fn commit(&mut self) -> DbResult<()> {
        self._commit().await
    }

    async fn rollback(&mut self) -> DbResult<()> {
        self._rollback().await
    }

    async fn get_collection_timestamp(
        &mut self,
        params: params::GetCollectionTimestamp,
    ) -> DbResult<SyncTimestamp> {
        let collection_id = self._get_collection_id(&params.collection).await?;
        if let Some(modified) = self
            .session
            .coll_modified_cache
            .get(&(params.user_id.clone(), collection_id))
        {
            return Ok(*modified);
        }
        let (sqlparams, mut sqlparam_types) = params! {
            "fxa_uid" => params.user_id.fxa_uid,
            "fxa_kid" => params.user_id.fxa_kid,
            "collection_id" => collection_id,
            "pretouch_ts" => PRETOUCH_TS.to_owned(),
        };
        sqlparam_types.insert("pretouch_ts".to_owned(), as_type(TypeCode::TIMESTAMP));

        let result = self
            .sql(
                "SELECT modified
                   FROM user_collections
                  WHERE fxa_uid = @fxa_uid
                    AND fxa_kid = @fxa_kid
                    AND collection_id = @collection_id
                    AND modified > @pretouch_ts",
            )
            .await?
            .params(sqlparams)
            .param_types(sqlparam_types)
            .execute(&self.conn)?
            .one_or_none()
            .await?
            .ok_or_else(DbError::collection_not_found)?;
        let modified = sync_timestamp_from_rfc3339(result[0].get_string_value())?;
        Ok(modified)
    }

    async fn get_collection_timestamps(
        &mut self,
        user_id: params::GetCollectionTimestamps,
    ) -> DbResult<results::GetCollectionTimestamps> {
        let (sqlparams, mut sqlparam_types) = params! {
            "fxa_uid" => user_id.fxa_uid,
            "fxa_kid" => user_id.fxa_kid,
            "collection_id" => TOMBSTONE,
            "pretouch_ts" => PRETOUCH_TS.to_owned(),
        };
        sqlparam_types.insert("pretouch_ts".to_owned(), as_type(TypeCode::TIMESTAMP));
        let mut streaming = self
            .sql(
                "SELECT collection_id, modified
                   FROM user_collections
                  WHERE fxa_uid = @fxa_uid
                    AND fxa_kid = @fxa_kid
                    AND collection_id != @collection_id
                    AND modified > @pretouch_ts",
            )
            .await?
            .params(sqlparams)
            .param_types(sqlparam_types)
            .execute(&self.conn)?;
        let mut results = HashMap::new();
        while let Some(row) = streaming.try_next().await? {
            let collection_id = row[0]
                .get_string_value()
                .parse::<i32>()
                .map_err(|e| DbError::integrity(e.to_string()))?;
            let modified = sync_timestamp_from_rfc3339(row[1].get_string_value())?;
            results.insert(collection_id, modified);
        }
        self.map_collection_names(results).await
    }

    async fn get_collection_counts(
        &mut self,
        user_id: params::GetCollectionCounts,
    ) -> DbResult<results::GetCollectionCounts> {
        let (sqlparams, sqlparam_types) = params! {
            "fxa_uid" => user_id.fxa_uid,
            "fxa_kid" => user_id.fxa_kid,
        };
        let mut streaming = self
            .sql(
                "SELECT collection_id, COUNT(collection_id)
                   FROM bsos
                  WHERE fxa_uid = @fxa_uid
                    AND fxa_kid = @fxa_kid
                    AND expiry > CURRENT_TIMESTAMP()
                  GROUP BY collection_id",
            )
            .await?
            .params(sqlparams)
            .param_types(sqlparam_types)
            .execute(&self.conn)?;
        let mut counts = HashMap::new();
        while let Some(row) = streaming.try_next().await? {
            let collection_id = row[0]
                .get_string_value()
                .parse::<i32>()
                .map_err(|e| DbError::integrity(e.to_string()))?;
            let count = row[1]
                .get_string_value()
                .parse::<i64>()
                .map_err(|e| DbError::integrity(e.to_string()))?;
            counts.insert(collection_id, count);
        }
        self.map_collection_names(counts).await
    }

    async fn get_collection_usage(
        &mut self,
        user_id: params::GetCollectionUsage,
    ) -> DbResult<results::GetCollectionUsage> {
        let (sqlparams, sqlparam_types) = params! {
            "fxa_uid" => user_id.fxa_uid,
            "fxa_kid" => user_id.fxa_kid
        };
        let mut streaming = self
            .sql(&format!(
                "SELECT collection_id, COALESCE(SUM({PAYLOAD_BYTES}), 0)
                   FROM bsos
                  WHERE fxa_uid = @fxa_uid
                    AND fxa_kid = @fxa_kid
                    AND expiry > CURRENT_TIMESTAMP()
                  GROUP BY collection_id"
            ))
            .await?
            .params(sqlparams)
            .param_types(sqlparam_types)
            .execute(&self.conn)?;
        let mut usages = HashMap::new();
        while let Some(row) = streaming.try_next().await? {
            let collection_id = row[0]
                .get_string_value()
                .parse::<i32>()
                .map_err(|e| DbError::integrity(e.to_string()))?;
            let usage = row[1]
                .get_string_value()
                .parse::<i64>()
                .map_err(|e| DbError::integrity(e.to_string()))?;
            usages.insert(collection_id, usage);
        }
        self.map_collection_names(usages).await
    }

    async fn get_storage_timestamp(
        &mut self,
        user_id: params::GetStorageTimestamp,
    ) -> DbResult<SyncTimestamp> {
        let (sqlparams, mut sqlparam_types) = params! {
            "fxa_uid" => user_id.fxa_uid,
            "fxa_kid" => user_id.fxa_kid,
            "pretouch_ts" => PRETOUCH_TS.to_owned(),
        };
        sqlparam_types.insert("pretouch_ts".to_owned(), as_type(TypeCode::TIMESTAMP));
        let row = self
            .sql(
                "SELECT MAX(modified)
                   FROM user_collections
                  WHERE fxa_uid = @fxa_uid
                    AND fxa_kid = @fxa_kid
                    AND modified > @pretouch_ts",
            )
            .await?
            .params(sqlparams)
            .param_types(sqlparam_types)
            .execute(&self.conn)?
            .one()
            .await?;
        if row[0].has_null_value() {
            Ok(SyncTimestamp::zero())
        } else {
            sync_timestamp_from_rfc3339(row[0].get_string_value())
        }
    }

    async fn get_storage_usage(
        &mut self,
        user_id: params::GetStorageUsage,
    ) -> DbResult<results::GetStorageUsage> {
        let (sqlparams, sqlparam_types) = params! {
            "fxa_uid" => user_id.fxa_uid,
            "fxa_kid" => user_id.fxa_kid
        };
        let result = self
            .sql(&format!(
                "SELECT COALESCE(SUM({PAYLOAD_BYTES}), 0)
                   FROM bsos
                  WHERE fxa_uid = @fxa_uid
                    AND fxa_kid = @fxa_kid
                    AND expiry > CURRENT_TIMESTAMP()
                  GROUP BY fxa_uid"
            ))
            .await?
            .params(sqlparams)
            .param_types(sqlparam_types)
            .execute(&self.conn)?
            .one_or_none()
            .await?;
        if let Some(result) = result {
            let usage = result[0]
                .get_string_value()
                .parse::<i64>()
                .map_err(|e| DbError::integrity(e.to_string()))?;
            Ok(usage as u64)
        } else {
            Ok(0)
        }
    }

    async fn get_quota_usage(
        &mut self,
        params: params::GetQuotaUsage,
    ) -> DbResult<results::GetQuotaUsage> {
        if !self.quota.enabled {
            return Ok(results::GetQuotaUsage::default());
        }
        let check_sql = "SELECT COALESCE(SUM(COALESCE(total_bytes, 0)), 0), \
                                COALESCE(SUM(COALESCE(count, 0)), 0)
            FROM user_collections
           WHERE fxa_uid = @fxa_uid
             AND fxa_kid = @fxa_kid";
        let (sqlparams, sqlparam_types) = params! {
            "fxa_uid" => params.user_id.fxa_uid.clone(),
            "fxa_kid" => params.user_id.fxa_kid.clone(),
        };
        let result = self
            .sql(check_sql)
            .await?
            .params(sqlparams)
            .param_types(sqlparam_types)
            .execute(&self.conn)?
            .one_or_none()
            .await?;
        if let Some(result) = result {
            let total_bytes = if self.quota.enabled {
                result[0]
                    .get_string_value()
                    .parse::<usize>()
                    .map_err(|e| DbError::integrity(e.to_string()))?
            } else {
                0
            };
            let count = result[1]
                .get_string_value()
                .parse::<i32>()
                .map_err(|e| DbError::integrity(e.to_string()))?;
            Ok(results::GetQuotaUsage { total_bytes, count })
        } else {
            Ok(results::GetQuotaUsage::default())
        }
    }

    async fn delete_storage(&mut self, user_id: params::DeleteStorage) -> DbResult<()> {
        // Also deletes child bsos/batch rows (INTERLEAVE IN PARENT
        // user_collections ON DELETE CASCADE)
        let (sqlparams, sqlparam_types) = params! {
            "fxa_uid" => user_id.fxa_uid,
            "fxa_kid" => user_id.fxa_kid
        };
        self.sql(
            "DELETE FROM user_collections
              WHERE fxa_uid = @fxa_uid
                AND fxa_kid = @fxa_kid",
        )
        .await?
        .params(sqlparams)
        .param_types(sqlparam_types)
        .execute_dml(&self.conn)
        .await?;
        Ok(())
    }

    async fn delete_collection(
        &mut self,
        params: params::DeleteCollection,
    ) -> DbResult<results::DeleteCollection> {
        // Also deletes child bsos/batch rows (INTERLEAVE IN PARENT
        // user_collections ON DELETE CASCADE)
        let collection_id = self._get_collection_id(&params.collection).await?;
        let (sqlparams, mut sqlparam_types) = params! {
            "fxa_uid" => params.user_id.fxa_uid.clone(),
            "fxa_kid" => params.user_id.fxa_kid.clone(),
            "collection_id" => collection_id,
            "pretouch_ts" => PRETOUCH_TS.to_owned(),
        };
        sqlparam_types.insert("pretouch_ts".to_owned(), as_type(TypeCode::TIMESTAMP));
        let affected_rows = self
            .sql(
                "DELETE FROM user_collections
                  WHERE fxa_uid = @fxa_uid
                    AND fxa_kid = @fxa_kid
                    AND collection_id = @collection_id
                    AND modified > @pretouch_ts",
            )
            .await?
            .params(sqlparams)
            .param_types(sqlparam_types)
            .execute_dml(&self.conn)
            .await?;
        if affected_rows > 0 {
            let mut tags = HashMap::default();
            tags.insert("collection".to_string(), params.collection);
            self.metrics
                .incr_with_tags("storage.spanner.delete_collection", tags);
            self.erect_tombstone(&params.user_id).await
        } else {
            self.get_storage_timestamp(params.user_id).await
        }
    }

    async fn update_collection(
        &mut self,
        params: params::UpdateCollection,
    ) -> DbResult<SyncTimestamp> {
        let timestamp = self.checked_timestamp()?;
        if !cfg!(debug_assertions) && self.session.updated_collection {
            // No need to touch it again (except during tests where we
            // currently reuse Dbs for multiple requests)
            return Ok(timestamp);
        }

        let (sqlparams, mut sqlparam_types) = params! {
            "fxa_uid" => params.user_id.fxa_uid,
            "fxa_kid" => params.user_id.fxa_kid,
            "collection_id" => params.collection_id,
            "modified" => timestamp.as_rfc3339()?,
        };
        sqlparam_types.insert("modified".to_owned(), as_type(TypeCode::TIMESTAMP));
        let result = self
            .sql(
                "SELECT 1
                   FROM user_collections
                  WHERE fxa_uid = @fxa_uid
                    AND fxa_kid = @fxa_kid
                    AND collection_id = @collection_id",
            )
            .await?
            .params(sqlparams.clone())
            .param_types(sqlparam_types.clone())
            .execute(&self.conn)?
            .one_or_none()
            .await?;
        if result.is_some() {
            let sql = "UPDATE user_collections
                    SET modified = @modified
                  WHERE fxa_uid = @fxa_uid
                    AND fxa_kid = @fxa_kid
                    AND collection_id = @collection_id";
            self.sql(sql)
                .await?
                .params(sqlparams)
                .param_types(sqlparam_types)
                .execute_dml(&self.conn)
                .await?;
        } else {
            let mut tags = HashMap::default();
            tags.insert("collection".to_owned(), params.collection);
            self.metrics
                .clone()
                .start_timer("storage.quota.init_totals", Some(tags));
            let update_sql = if self.quota.enabled {
                "INSERT INTO user_collections (fxa_uid, fxa_kid, collection_id, modified, count, total_bytes)
                VALUES (@fxa_uid, @fxa_kid, @collection_id, @modified, 0, 0)"
            } else {
                "INSERT INTO user_collections (fxa_uid, fxa_kid, collection_id, modified)
                VALUES (@fxa_uid, @fxa_kid, @collection_id, @modified)"
            };
            self.sql(update_sql)
                .await?
                .params(sqlparams)
                .param_types(sqlparam_types)
                .execute_dml(&self.conn)
                .await?;
        }
        self.session.updated_collection = true;
        Ok(timestamp)
    }

    async fn delete_bso(&mut self, params: params::DeleteBso) -> DbResult<results::DeleteBso> {
        let collection_id = self._get_collection_id(&params.collection).await?;
        let user_id = params.user_id.clone();
        let (sqlparams, sqlparam_types) = params! {
            "fxa_uid" => params.user_id.fxa_uid,
            "fxa_kid" => params.user_id.fxa_kid,
            "collection_id" => collection_id,
            "bso_id" => params.id,
        };
        let affected_rows = self
            .sql(
                "DELETE FROM bsos
                  WHERE fxa_uid = @fxa_uid
                    AND fxa_kid = @fxa_kid
                    AND collection_id = @collection_id
                    AND bso_id = @bso_id",
            )
            .await?
            .params(sqlparams)
            .param_types(sqlparam_types)
            .execute_dml(&self.conn)
            .await?;
        if affected_rows == 0 {
            Err(DbError::bso_not_found())
        } else {
            self.metrics.incr("storage.spanner.delete_bso");
            Ok(self
                .update_user_collection_quotas(&user_id, collection_id)
                .await?)
        }
    }

    async fn delete_bsos(&mut self, params: params::DeleteBsos) -> DbResult<results::DeleteBsos> {
        let user_id = params.user_id.clone();
        let collection_id = self._get_collection_id(&params.collection).await?;

        let (sqlparams, sqlparam_types) = params! {
            "fxa_uid" => user_id.fxa_uid,
            "fxa_kid" => user_id.fxa_kid,
            "collection_id" => collection_id,
            "ids" => params.ids,
        };
        self.sql(
            "DELETE FROM bsos
              WHERE fxa_uid = @fxa_uid
                AND fxa_kid = @fxa_kid
                AND collection_id = @collection_id
                AND bso_id IN UNNEST(@ids)",
        )
        .await?
        .params(sqlparams)
        .param_types(sqlparam_types)
        .execute_dml(&self.conn)
        .await?;
        let mut tags = HashMap::default();
        tags.insert("collection".to_string(), params.collection.clone());
        self.metrics
            .incr_with_tags("self.storage.delete_bsos", tags);
        self.update_user_collection_quotas(&params.user_id, collection_id)
            .await
    }

    async fn get_bsos(&mut self, params: params::GetBsos) -> DbResult<results::GetBsos> {
        let query = "\
            SELECT bso_id, sortindex, payload, modified, expiry, payload_link,
                   payload_size
              FROM bsos
             WHERE fxa_uid = @fxa_uid
               AND fxa_kid = @fxa_kid
               AND collection_id = @collection_id
               AND expiry > CURRENT_TIMESTAMP()";
        let limit = params.limit.map(i64::from).unwrap_or(-1);
        let params::Offset { offset, timestamp } = params.offset.unwrap_or_default();
        let sort = params.sort;

        let mut streaming = self.bsos_query(query, params).await?;
        let mut bsos = vec![];
        while let Some(row) = streaming.try_next().await? {
            bsos.push(bso_from_row(row)?);
        }

        // NOTE: when bsos.len() == 0, server-syncstorage (the Python impl)
        // makes an additional call to get_collection_timestamp to potentially
        // trigger CollectionNotFound errors.  However it ultimately eats the
        // CollectionNotFound and returns empty anyway, for the sake of
        // backwards compat.:
        // https://bugzilla.mozilla.org/show_bug.cgi?id=963332

        let next_offset = if limit >= 0 && bsos.len() > limit as usize {
            bsos.pop();
            let modifieds: Vec<i64> = bsos.iter().map(|r| r.modified.as_i64()).collect();
            self.encode_next_offset(sort, offset, timestamp.map(|t| t.as_i64()), modifieds)
        } else {
            None
        };

        Ok(results::GetBsos {
            items: bsos,
            offset: next_offset,
        })
    }

    async fn get_bso_ids(&mut self, params: params::GetBsos) -> DbResult<results::GetBsoIds> {
        let limit = params.limit.map(i64::from).unwrap_or(-1);
        let params::Offset { offset, timestamp } = params.offset.unwrap_or_default();
        let sort = params.sort;

        let query = "\
            SELECT bso_id, modified
              FROM bsos
             WHERE fxa_uid = @fxa_uid
               AND fxa_kid = @fxa_kid
               AND collection_id = @collection_id
               AND expiry > CURRENT_TIMESTAMP()";
        let mut stream = self.bsos_query(query, params).await?;

        let mut ids = vec![];
        let mut modifieds = vec![];
        while let Some(mut row) = stream.try_next().await? {
            ids.push(row[0].take_string_value());
            modifieds.push(sync_timestamp_from_rfc3339(row[1].get_string_value())?.as_i64());
        }
        // NOTE: when bsos.len() == 0, server-syncstorage (the Python impl)
        // makes an additional call to get_collection_timestamp to potentially
        // trigger CollectionNotFound errors.  However it ultimately eats the
        // CollectionNotFound and returns empty anyway, for the sake of
        // backwards compat.:
        // https://bugzilla.mozilla.org/show_bug.cgi?id=963332

        let next_offset = if limit >= 0 && ids.len() > limit as usize {
            ids.pop();
            modifieds.pop();
            self.encode_next_offset(sort, offset, timestamp.map(|t| t.as_i64()), modifieds)
        } else {
            None
        };

        Ok(results::GetBsoIds {
            items: ids,
            offset: next_offset,
        })
    }

    async fn get_bso(&mut self, params: params::GetBso) -> DbResult<Option<results::GetBso>> {
        let collection_id = self._get_collection_id(&params.collection).await?;
        let (sqlparams, sqlparam_types) = params! {
            "fxa_uid" => params.user_id.fxa_uid,
            "fxa_kid" => params.user_id.fxa_kid,
            "collection_id" => collection_id,
            "bso_id" => params.id,
        };
        self.sql(
            "SELECT bso_id, sortindex, payload, modified, expiry, payload_link,
                   payload_size
               FROM bsos
              WHERE fxa_uid = @fxa_uid
                AND fxa_kid = @fxa_kid
                AND collection_id = @collection_id
                AND bso_id = @bso_id
                AND expiry > CURRENT_TIMESTAMP()",
        )
        .await?
        .params(sqlparams)
        .param_types(sqlparam_types)
        .execute(&self.conn)?
        .one_or_none()
        .await?
        .map(bso_from_row)
        .transpose()
    }

    async fn get_bso_timestamp(
        &mut self,
        params: params::GetBsoTimestamp,
    ) -> DbResult<SyncTimestamp> {
        let collection_id = self._get_collection_id(&params.collection).await?;
        let (sqlparams, sqlparam_types) = params! {
            "fxa_uid" => params.user_id.fxa_uid,
            "fxa_kid" => params.user_id.fxa_kid,
            "collection_id" => collection_id,
            "bso_id" => params.id,
        };

        self.sql(
            "SELECT modified
               FROM bsos
              WHERE fxa_uid = @fxa_uid
                AND fxa_kid = @fxa_kid
                AND collection_id = @collection_id
                AND bso_id = @bso_id
                AND expiry > CURRENT_TIMESTAMP()",
        )
        .await?
        .params(sqlparams)
        .param_types(sqlparam_types)
        .execute(&self.conn)?
        .one_or_none()
        .await?
        .map_or_else(
            || Ok(SyncTimestamp::zero()),
            |row| sync_timestamp_from_rfc3339(row[0].get_string_value()),
        )
    }

    async fn put_bso(&mut self, params: params::PutBso) -> DbResult<results::PutBso> {
        let user_id = params.user_id;
        let collection_id = self.get_or_create_collection_id(&params.collection).await?;

        self.check_quota(&user_id, &params.collection).await?;

        // Ensure a parent record exists in user_collections before writing to bsos
        let timestamp = self
            .update_collection(params::UpdateCollection {
                user_id: user_id.clone(),
                collection_id,
                collection: params.collection,
            })
            .await?;

        self.put_bso_dml(
            &user_id,
            collection_id,
            params::PostCollectionBso {
                id: params.id,
                sortindex: params.sortindex,
                payload: params.payload,
                payload_link: params.payload_link,
                payload_size: params.payload_size,
                ttl: params.ttl,
            },
            timestamp,
        )
        .await?;

        self.update_user_collection_quotas(&user_id, collection_id)
            .await
    }

    async fn post_bsos(&mut self, params: params::PostBsos) -> DbResult<SyncTimestamp> {
        let user_id = params.user_id;
        let collection_id = self.get_or_create_collection_id(&params.collection).await?;

        if !params.for_batch {
            self.check_quota(&user_id, &params.collection).await?;
        }

        let load_size: usize = params
            .bsos
            .iter()
            .map(|bso| bso.payload.as_ref().map_or(0, String::len))
            .sum();
        if load_size > MAX_SPANNER_LOAD_SIZE {
            self.metrics.clone().incr("error.tooMuchData");
            trace!(
                "⚠️Attempted to load too much data into Spanner: {:?} bytes",
                load_size
            );
            return Err(DbError::too_large(format!(
                "Committed data too large: {}",
                load_size
            )));
        }

        // Ensure a parent record exists in user_collections before writing to bsos
        let timestamp = self
            .update_collection(params::UpdateCollection {
                user_id: user_id.clone(),
                collection_id,
                collection: params.collection,
            })
            .await?;

        self.post_bsos_dml(&user_id, collection_id, params.bsos, timestamp)
            .await?;

        if !params.for_batch {
            self.update_user_collection_quotas(&user_id, collection_id)
                .await?;
        }
        Ok(timestamp)
    }

    async fn check(&mut self) -> DbResult<results::Check> {
        // TODO: is there a better check than just fetching UTC?
        self.sql("SELECT CURRENT_TIMESTAMP()")
            .await?
            .execute(&self.conn)?
            .one()
            .await?;
        Ok(true)
    }

    fn get_connection_info(&self) -> results::ConnectionInfo {
        let session = self.conn.session.clone();
        let now = crate::now();
        results::ConnectionInfo {
            spanner_age: session
                .create_time
                .into_option()
                .map(|time| now - time.seconds)
                .unwrap_or_default(),
            spanner_idle: session
                .approximate_last_use_time
                .into_option()
                .map(|time| now - time.seconds)
                .unwrap_or_default(),
            age: now - self.conn.create_time,
        }
    }

    #[cfg(debug_assertions)]
    async fn create_collection(&mut self, name: &str) -> DbResult<i32> {
        self._create_collection(name).await
    }

    #[cfg(debug_assertions)]
    async fn get_collection_id(&mut self, name: &str) -> DbResult<i32> {
        self._get_collection_id(name).await
    }

    #[cfg(debug_assertions)]
    fn timestamp(&self) -> SyncTimestamp {
        self.checked_timestamp()
            .expect("set_timestamp() not called yet for SpannerDb")
    }

    #[cfg(debug_assertions)]
    fn set_timestamp(&mut self, timestamp: SyncTimestamp) {
        self.session.timestamp = Some(timestamp);
    }

    #[cfg(debug_assertions)]
    async fn clear_coll_cache(&mut self) -> Result<(), Self::Error> {
        self.coll_cache.clear().await;
        Ok(())
    }

    #[cfg(debug_assertions)]
    fn set_quota(&mut self, enabled: bool, limit: usize, enforced: bool) {
        self.quota = syncstorage_settings::Quota {
            size: limit,
            enabled,
            enforced,
        };
    }
}

fn sync_timestamp_from_rfc3339(val: &str) -> Result<SyncTimestamp, DbError> {
    SyncTimestamp::from_rfc3339(val).map_err(|e| DbError::integrity(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `TransactionOptions.exclude_txn_from_change_streams` has no generated
    /// setter (see [`EXCLUDE_TXN_FROM_CHANGE_STREAMS_FIELD`]), so nothing but
    /// the encoded bytes can show it lands where Spanner reads it. A wrong
    /// field number would otherwise fail silently: Spanner would skip it as an
    /// unknown field and keep capturing every transaction.
    #[test]
    fn exclude_txn_from_change_streams_is_field_5() {
        let bytes = transaction_options(true, true).write_to_bytes().unwrap();
        // 0x0a 0x00: field 1 (read_write), an empty message.
        // 0x28 0x01: field 5 (5 << 3 | varint = 40), true.
        assert_eq!(bytes, [0x0a, 0x00, 0x28, 0x01]);
    }

    #[test]
    fn write_without_exclusion_is_unchanged() {
        let bytes = transaction_options(true, false).write_to_bytes().unwrap();
        assert_eq!(bytes, [0x0a, 0x00]);
    }

    /// Reads produce no change records, so the flag is never worth sending on
    /// one.
    #[test]
    fn reads_are_never_excluded() {
        let bytes = transaction_options(false, true).write_to_bytes().unwrap();
        // 0x12 0x00: field 2 (read_only), an empty message.
        assert_eq!(bytes, [0x12, 0x00]);
    }
}
