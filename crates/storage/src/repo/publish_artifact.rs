//! Immutable, record-scoped inputs and the first rendered report.
use sha2::{Digest, Sha256};
use sqlx::FromRow;
use time::OffsetDateTime;

use super::{
    publish_record::NewPublishRecord,
    publish_record_sql::{ADVANCE_RENDERED_SQL, CREATE_IF_NEW_SQL},
};
use crate::{StorageError, StoragePool, classify_db_error};

pub struct NewRenderArtifact<'a> {
    pub relative_path: &'a str,
    pub markdown_content: &'a str,
}

#[derive(Debug, PartialEq, Eq, FromRow)]
pub struct StoredRenderArtifactMetadata {
    pub relative_path: String,
    pub content_sha256: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct StoredRenderArtifact {
    pub relative_path: String,
    pub markdown_content: String,
    pub content_sha256: String,
}

// The transaction and SQL are identical on both databases. Expand with a
// concrete pool so sqlx keeps its backend-specific argument and result types.
macro_rules! with_pool {
    ($storage:expr, $pool:ident => $body:expr) => {
        match $storage {
            StoragePool::Sqlite($pool) => $body,
            StoragePool::Postgres($pool) => $body,
        }
    };
}

pub(super) async fn create(
    storage: &StoragePool,
    record: &NewPublishRecord,
    inputs: Option<&str>,
) -> Result<Option<i64>, StorageError> {
    with_pool!(storage, pool => {
        let query = sqlx::query_scalar::<_, i64>(CREATE_IF_NEW_SQL)
            .bind(&record.idempotency_key)
            .bind(&record.category_key)
            .bind(&record.report_date)
            .bind(&record.target_timezone)
            .bind(record.render_version)
            .bind(record.selection_policy_version)
            .bind(&record.remote_target);
        let on_create_error = |e| classify_db_error(e, "publish_records", &record.idempotency_key);
        let Some(inputs) = inputs else {
            return query.fetch_optional(pool).await.map_err(on_create_error);
        };
        let mut tx = pool.begin().await?;
        let id = query.fetch_optional(&mut *tx).await.map_err(on_create_error)?;
        if let Some(id) = id {
            sqlx::query("INSERT INTO publish_render_artifacts (publish_record_id, frozen_inputs) VALUES ($1, $2)")
                .bind(id)
                .bind(inputs)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(id)
    })
}

pub(super) async fn inputs(storage: &StoragePool, id: i64) -> Result<Option<String>, StorageError> {
    const SQL: &str =
        "SELECT frozen_inputs FROM publish_render_artifacts WHERE publish_record_id = $1";
    Ok(with_pool!(storage, pool => sqlx::query_scalar(SQL).bind(id).fetch_optional(pool).await?))
}

pub(super) async fn metadata(
    storage: &StoragePool,
    id: i64,
) -> Result<Option<StoredRenderArtifactMetadata>, StorageError> {
    const SQL: &str = "SELECT relative_path, content_sha256 FROM publish_render_artifacts WHERE publish_record_id = $1 AND relative_path IS NOT NULL";
    Ok(with_pool!(storage, pool => sqlx::query_as(SQL).bind(id).fetch_optional(pool).await?))
}

pub(super) async fn load(
    storage: &StoragePool,
    id: i64,
) -> Result<Option<StoredRenderArtifact>, StorageError> {
    const SQL: &str = "SELECT relative_path, markdown_content, content_sha256 FROM publish_render_artifacts WHERE publish_record_id = $1 AND relative_path IS NOT NULL";
    let row: Option<(String, Vec<u8>, String)> =
        with_pool!(storage, pool => sqlx::query_as(SQL).bind(id).fetch_optional(pool).await?);
    let Some((relative_path, bytes, content_sha256)) = row else {
        return Ok(None);
    };
    if content_sha256 != content_digest(&bytes) {
        return Err(StorageError::Corruption(format!(
            "publish record {id}: rendered report SHA-256 mismatch"
        )));
    }
    let markdown_content = String::from_utf8(bytes).map_err(|_| {
        StorageError::Corruption(format!(
            "publish record {id}: rendered report contains invalid UTF-8"
        ))
    })?;
    Ok(Some(StoredRenderArtifact {
        relative_path,
        markdown_content,
        content_sha256,
    }))
}

fn content_digest(markdown: &[u8]) -> String {
    format!("{:x}", Sha256::digest(markdown))
}

pub(super) async fn commit(
    storage: &StoragePool,
    id: i64,
    owner: &str,
    now: OffsetDateTime,
    artifact: &NewRenderArtifact<'_>,
) -> Result<bool, StorageError> {
    // Lock the record before the artifact, as with every other stage advance.
    // A missing legacy row or a previously sealed artifact rolls back the CAS.
    let digest = content_digest(artifact.markdown_content.as_bytes());
    with_pool!(storage, pool => {
        let mut tx = pool.begin().await?;
        let advanced = sqlx::query(ADVANCE_RENDERED_SQL)
            .bind("rendered")
            .bind(now)
            .bind(None::<&str>)
            .bind(None::<&str>)
            .bind(None::<&str>)
            .bind(now)
            .bind(id)
            .bind(owner)
            .bind("snapshot_frozen")
            .execute(&mut *tx)
            .await?;
        if advanced.rows_affected() != 1 {
            tx.rollback().await?;
            return Ok(false);
        }
        let sealed = sqlx::query(
            "UPDATE publish_render_artifacts SET relative_path = $1, markdown_content = $2, content_sha256 = $3
             WHERE publish_record_id = $4 AND relative_path IS NULL",
        )
        .bind(artifact.relative_path)
        .bind(artifact.markdown_content.as_bytes())
        .bind(&digest)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        if sealed.rows_affected() != 1 {
            tx.rollback().await?;
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    })
}
