use std::sync::Arc;
use std::time::Duration as StdDuration;

use rss_ai_news_config::{CategoryConfig, SourceConfig, SourceSecrets};
use rss_ai_news_domain::SecretString;
use rss_ai_news_domain::dto::feed::{FeedEntryMeta, FeedFetchRequest};
use rss_ai_news_domain::error::ClassifiedError;
use rss_ai_news_domain::link_normalizer::normalize_link;
use rss_ai_news_domain::model::FeedSource;
use rss_ai_news_domain::state::{FeedKind, FeedSourceStatus};
use rss_ai_news_feed::{TransportCharset, parse_feed_with_charset};
use rss_ai_news_storage::{FeedEndpoint, FeedEntryInsertOutcome, NewFeedEntry, StorageError};
use serde_json::json;
use time::OffsetDateTime;
use tokio::task::JoinSet;

use crate::artifact::ArtifactWriter;
use crate::context::IngestDeps;
use crate::events::RunEventEmitter;
use crate::flows::maintenance::purge_expired_artifacts;

#[derive(Debug, Clone, Default)]
pub struct IngestOptions {
    pub category_keys: Vec<String>,
    pub max_sources: Option<usize>,
}

#[derive(Debug, Default, Clone)]
pub struct IngestSummary {
    pub sources_attempted: u32,
    pub sources_succeeded: u32,
    pub sources_not_modified: u32,
    pub sources_failed: u32,
    /// Task panic/cancel has no source outcome. Kept separate from business failures.
    /// `sources_attempted == succeeded + not_modified + failed + tasks_panicked`.
    pub tasks_panicked: u32,
    pub entries_discovered: u32,
    pub entries_inserted: u32,
    pub entries_uid_dup: u32,
    pub entries_link_dup: u32,
    /// Sources whose failure came from our own storage (subset of `sources_failed`).
    pub sources_storage_failed: u32,
    /// First 32 business failures in completion order; success details are not retained.
    pub failure_samples: Vec<IngestSourceOutcome>,
}

#[derive(Debug, Clone)]
pub struct IngestSourceOutcome {
    pub source_id: i64,
    pub category_key: String,
    pub source_key: String,
    pub status: IngestSourceStatus,
    pub entries_discovered: u32,
    pub entries_inserted: u32,
    pub entries_uid_dup: u32,
    pub entries_link_dup: u32,
    pub error_kind: Option<String>,
    /// The failure came from our own storage (source row, entry inserts),
    /// not from the remote feed; the CLI reports it as a run failure.
    pub storage_failed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestSourceStatus {
    Succeeded,
    NotModified,
    Failed,
}

#[derive(Debug, Clone)]
struct SourceTask {
    category_key: String,
    source_key: String,
    source_id: i64,
    existing_etag: Option<String>,
    existing_last_modified: Option<String>,
    feed_url: String,
    feed_kind: FeedKind,
    rsshub_access_key: Option<SecretString>,
}

pub struct IngestFlow {
    ctx: Arc<IngestDeps>,
    categories: Vec<CategoryConfig>,
    source_secrets: SourceSecrets,
}

impl IngestFlow {
    pub fn new(ctx: Arc<IngestDeps>, categories: Vec<CategoryConfig>) -> Self {
        Self::with_source_secrets(ctx, categories, SourceSecrets::default())
    }

    pub fn with_source_secrets(
        ctx: Arc<IngestDeps>,
        categories: Vec<CategoryConfig>,
        source_secrets: SourceSecrets,
    ) -> Self {
        Self {
            ctx,
            categories,
            source_secrets,
        }
    }

    pub async fn run(&self, opts: IngestOptions) -> IngestSummary {
        let emitter = RunEventEmitter {
            run_id: &self.ctx.run.run_id,
            stage: "ingest",
            repo: self.ctx.event_repo.as_ref(),
        };
        emitter
            .emit(
                "run_started",
                "info",
                None,
                None,
                "ingest run started",
                None,
            )
            .await;

        purge_expired_artifacts(self.ctx.artifact_repo.as_ref(), &emitter).await;
        let mut summary = IngestSummary::default();
        let source_configs = self.collect_enabled_sources(&opts);
        let concurrent_feeds = self.ctx.http.concurrent_feeds.max(1) as usize;
        let mut join_set = JoinSet::new();

        for (category, source) in source_configs {
            summary.sources_attempted += 1;
            if join_set.len() >= concurrent_feeds
                && let Some(result) = join_set.join_next().await
            {
                match result {
                    Ok(outcome) => summary.record(outcome),
                    Err(error) => {
                        tracing::error!("ingest source task panicked or was cancelled: {error}");
                        summary.tasks_panicked += 1;
                    }
                }
            }
            match self.resolve_source(category, source).await {
                Ok(task) => {
                    let ctx = Arc::clone(&self.ctx);
                    join_set.spawn(Self::process_source(ctx, task));
                }
                Err(error) => {
                    tracing::warn!(
                        category_key = %category.category.key,
                        source_key = %source.key,
                        "failed to resolve feed source: {error}"
                    );
                    summary.record(IngestSourceOutcome {
                        source_id: 0,
                        category_key: category.category.key.clone(),
                        source_key: source.key.clone(),
                        status: IngestSourceStatus::Failed,
                        entries_discovered: 0,
                        entries_inserted: 0,
                        entries_uid_dup: 0,
                        entries_link_dup: 0,
                        error_kind: Some(error.error_kind().to_string()),
                        storage_failed: true,
                    });
                }
            }
        }

        while let Some(result) = join_set.join_next().await {
            match result {
                Ok(outcome) => summary.record(outcome),
                Err(error) => {
                    tracing::error!("ingest source task panicked or was cancelled: {error}");
                    summary.tasks_panicked += 1;
                }
            }
        }

        emitter
            .emit(
                "run_completed",
                "info",
                None,
                None,
                "ingest run completed",
                Some(json!({
                    "sources_attempted": summary.sources_attempted,
                    "sources_succeeded": summary.sources_succeeded,
                    "sources_not_modified": summary.sources_not_modified,
                    "sources_failed": summary.sources_failed,
                    "tasks_panicked": summary.tasks_panicked,
                    "entries_discovered": summary.entries_discovered,
                    "entries_inserted": summary.entries_inserted,
                    "entries_uid_dup": summary.entries_uid_dup,
                    "entries_link_dup": summary.entries_link_dup,
                })),
            )
            .await;

        summary
    }

    fn collect_enabled_sources<'a>(
        &'a self,
        opts: &'a IngestOptions,
    ) -> impl Iterator<Item = (&'a CategoryConfig, &'a SourceConfig)> {
        self.categories
            .iter()
            .filter(|category| {
                opts.category_keys.is_empty()
                    || opts
                        .category_keys
                        .iter()
                        .any(|key| key == &category.category.key)
            })
            .flat_map(|category| {
                category
                    .sources
                    .iter()
                    .filter(|source| source.enabled)
                    .map(move |source| (category, source))
            })
            .take(opts.max_sources.unwrap_or(usize::MAX))
    }

    /// W16（docs/plan/16-config-versioning.md §6）：拿"当前生效 config 版本"
    /// 行 id。CLI 路径下启动期 seed 已保证 active 行跟随真实 sha，走读分支；
    /// 库内嵌/测试无 active 行时 seed placeholder（tag 显式标
    /// `ingest-bootstrap` 让 admin 一眼看出是回退路径），下次 CLI 启动被
    /// rotate 收编为 superseded。
    async fn active_config_version_id(&self) -> Result<i64, rss_ai_news_storage::StorageError> {
        self.ctx
            .rule_version_repo
            .active_rule_or_register(
                "config",
                "ingest-bootstrap",
                "auto-registered by ingest when no active config rule existed",
                "ingest-bootstrap",
            )
            .await
    }

    async fn resolve_source(
        &self,
        category: &CategoryConfig,
        source: &SourceConfig,
    ) -> Result<SourceTask, rss_ai_news_storage::StorageError> {
        let existing = self
            .ctx
            .feed_source_repo
            .find_by_keys(&category.category.key, &source.key)
            .await?;
        let feed_source = if let Some(existing) = existing {
            let needs_sync = existing.display_name != source.display_name
                || existing.feed_url != source.feed_url
                || existing.feed_kind != source.feed_kind
                || existing.status != FeedSourceStatus::Active
                || existing.priority != i64::from(source.priority);
            if needs_sync {
                let endpoint_changed =
                    existing.feed_url != source.feed_url || existing.feed_kind != source.feed_kind;
                let mut updated = existing;
                updated.display_name = source.display_name.clone();
                updated.feed_url = source.feed_url.clone();
                updated.feed_kind = source.feed_kind;
                updated.status = FeedSourceStatus::Active;
                updated.priority = i64::from(source.priority);
                // W16 §6：行被配置变化触发重写时，版本戳必须跟随触发这次
                // 重写的 config（旧值是上一份 config 的事实，继续沿用会让
                // "哪个配置产生了这行"在审计上指错）。仅 needs_sync 时多
                // 一次 active_rule 读，不影响无变化热路径。
                updated.config_version = self.active_config_version_id().await?;
                updated.updated_at = OffsetDateTime::now_utc();
                if endpoint_changed {
                    updated.etag = None;
                    updated.last_modified = None;
                    updated.consecutive_failures = 0;
                    updated.last_error = None;
                    updated.last_error_kind = None;
                }
                let id = self.ctx.feed_source_repo.upsert(&updated).await?;
                self.read_back_source(id).await?
            } else {
                existing
            }
        } else {
            // F15-fix6：`feed_sources.config_version` 必须指向 `kind='config'`
            // 的 rule_versions 行（原硬编码 `1` 在测试/首次部署下可能指向
            // 其它 kind）。W16 起读路径收敛到 active_config_version_id helper，
            // 与 needs_sync 分支共用。
            let config_version_id = self.active_config_version_id().await?;
            let now = OffsetDateTime::now_utc();
            let new_source = FeedSource {
                id: 0,
                category_key: category.category.key.clone(),
                source_key: source.key.clone(),
                display_name: source.display_name.clone(),
                feed_url: source.feed_url.clone(),
                feed_kind: source.feed_kind,
                status: FeedSourceStatus::Active,
                priority: i64::from(source.priority),
                etag: None,
                last_modified: None,
                last_fetched_at: None,
                last_success_at: None,
                consecutive_failures: 0,
                last_error: None,
                last_error_kind: None,
                config_version: config_version_id,
                created_at: now,
                updated_at: now,
            };
            let id = self.ctx.feed_source_repo.upsert(&new_source).await?;
            self.read_back_source(id).await?
        };

        Ok(SourceTask {
            category_key: feed_source.category_key,
            source_key: feed_source.source_key,
            source_id: feed_source.id,
            existing_etag: feed_source.etag,
            existing_last_modified: feed_source.last_modified,
            feed_url: feed_source.feed_url,
            feed_kind: feed_source.feed_kind,
            rsshub_access_key: self
                .source_secrets
                .rsshub_access_key(&category.category.key, &source.key)
                .cloned(),
        })
    }

    /// Reads the row an upsert just wrote. A missing row is an integrity
    /// failure of this source (handled by the caller's per-source error
    /// branch), not a reason to abort the whole ingest.
    async fn read_back_source(&self, id: i64) -> Result<FeedSource, StorageError> {
        self.ctx
            .feed_source_repo
            .find_by_id(id)
            .await?
            .ok_or_else(|| source_row_missing(id))
    }

    async fn process_source(ctx: Arc<IngestDeps>, task: SourceTask) -> IngestSourceOutcome {
        let now = OffsetDateTime::now_utc();
        let emitter = RunEventEmitter {
            run_id: &ctx.run.run_id,
            stage: "ingest",
            repo: ctx.event_repo.as_ref(),
        };
        let mut outcome = IngestSourceOutcome {
            source_id: task.source_id,
            category_key: task.category_key.clone(),
            source_key: task.source_key.clone(),
            status: IngestSourceStatus::Failed,
            entries_discovered: 0,
            entries_inserted: 0,
            entries_uid_dup: 0,
            entries_link_dup: 0,
            error_kind: None,
            storage_failed: false,
        };

        // R2-S12: write-backs are guarded by the endpoint this request uses.
        let endpoint_url = task.feed_url.clone();
        let endpoint = FeedEndpoint {
            feed_url: &endpoint_url,
            feed_kind: task.feed_kind,
        };
        let fetch_request = FeedFetchRequest {
            source_id: task.source_id,
            category_key: task.category_key,
            source_key: task.source_key,
            feed_url: task.feed_url,
            feed_kind: task.feed_kind,
            rsshub_access_key: task.rsshub_access_key,
            etag: task.existing_etag,
            last_modified: task.existing_last_modified,
            timeout: StdDuration::from_secs(ctx.http.timeout_seconds),
        };

        let raw = match ctx.feed_fetcher.fetch_raw(&fetch_request).await {
            Ok(raw) => raw,
            Err(error) => {
                let message = error.display_user();
                emitter
                    .emit(
                        "source_fetch_failed",
                        "warn",
                        Some("feed_source"),
                        Some(task.source_id),
                        &message,
                        Some(json!({ "error_kind": error.error_kind() })),
                    )
                    .await;
                record_fetch_failure(
                    &ctx,
                    &mut outcome,
                    endpoint,
                    now,
                    &message,
                    error.error_kind(),
                )
                .await;
                return outcome;
            }
        };

        if raw.not_modified {
            // A 304 need not repeat the validators: keep the stored ones when
            // absent so the next request stays conditional (AC-P-01).
            match write_back(
                &ctx,
                ctx.feed_source_repo
                    .update_after_not_modified(
                        task.source_id,
                        endpoint,
                        raw.etag.as_deref(),
                        raw.last_modified.as_deref(),
                        now,
                        now,
                    )
                    .await,
                task.source_id,
                endpoint,
            )
            .await
            {
                Ok(WriteBack::Applied) => {}
                Ok(WriteBack::Stale) => {
                    outcome.error_kind = Some(STALE_ENDPOINT_KIND.to_string());
                    return outcome;
                }
                Err(error) => {
                    // The source state was not recorded: not a success.
                    tracing::warn!(
                        source_id = task.source_id,
                        "failed to update source success: {error}"
                    );
                    outcome.error_kind = Some(error.error_kind().to_string());
                    outcome.storage_failed = true;
                    return outcome;
                }
            }
            outcome.status = IngestSourceStatus::NotModified;
            return outcome;
        }

        // DR-S5: the response's charset decides the encoding after a BOM and
        // before the XML declaration; the artifact records it for replay.
        let charset = raw.transport_charset();
        let Some(raw_payload_bytes) = raw.raw_payload_bytes else {
            let message = "feed fetch returned no payload for non-304 response";
            emitter
                .emit(
                    "source_fetch_failed",
                    "warn",
                    Some("feed_source"),
                    Some(task.source_id),
                    message,
                    Some(json!({ "error_kind": "missing_payload" })),
                )
                .await;
            record_fetch_failure(
                &ctx,
                &mut outcome,
                endpoint,
                now,
                message,
                "missing_payload",
            )
            .await;
            return outcome;
        };

        let artifact_writer = ArtifactWriter {
            config: &ctx.artifact,
            repo: ctx.artifact_repo.as_ref(),
        };
        if !artifact_writer.waits_for_outcome() && artifact_writer.should_write(false) {
            write_feed_artifact(
                &artifact_writer,
                task.source_id,
                &raw_payload_bytes,
                charset,
            )
            .await;
        }
        let parsed = parse_feed_with_charset(&raw_payload_bytes, task.feed_kind, charset);
        // `on_failure` keeps the payload only when it does not parse.
        if artifact_writer.waits_for_outcome() && parsed.is_err() {
            write_feed_artifact(
                &artifact_writer,
                task.source_id,
                &raw_payload_bytes,
                charset,
            )
            .await;
        }

        let entries = match parsed {
            Ok(entries) => entries,
            Err(error) => {
                let message = error.display_user();
                emitter
                    .emit(
                        "source_fetch_failed",
                        "warn",
                        Some("feed_source"),
                        Some(task.source_id),
                        &message,
                        Some(json!({ "error_kind": error.error_kind() })),
                    )
                    .await;
                record_fetch_failure(
                    &ctx,
                    &mut outcome,
                    endpoint,
                    now,
                    &message,
                    error.error_kind(),
                )
                .await;
                return outcome;
            }
        };

        if let Err(error) =
            process_entries(&ctx, &emitter, &mut outcome, task.source_id, now, entries).await
        {
            let message = error.display_user();
            emitter
                .emit(
                    "source_persist_failed",
                    "error",
                    Some("feed_source"),
                    Some(task.source_id),
                    &message,
                    Some(json!({ "error_kind": error.error_kind() })),
                )
                .await;
            match write_back(
                &ctx,
                ctx.feed_source_repo
                    .update_after_fetch_failure(
                        task.source_id,
                        endpoint,
                        now,
                        &message,
                        error.error_kind(),
                    )
                    .await,
                task.source_id,
                endpoint,
            )
            .await
            {
                // A stale endpoint records nothing for B (R3E-S12); the
                // entry write failed in our own storage either way, so the
                // source stays a storage failure with that error's kind.
                Ok(WriteBack::Applied | WriteBack::Stale) => {}
                Err(storage_error) => {
                    tracing::warn!(
                        source_id = task.source_id,
                        "failed to update source persistence failure: {storage_error}"
                    );
                }
            }
            outcome.error_kind = Some(error.error_kind().to_string());
            outcome.storage_failed = true;
            return outcome;
        }

        match write_back(
            &ctx,
            ctx.feed_source_repo
                .update_after_fetch_success(
                    task.source_id,
                    endpoint,
                    raw.etag.as_deref(),
                    raw.last_modified.as_deref(),
                    now,
                    now,
                )
                .await,
            task.source_id,
            endpoint,
        )
        .await
        {
            Ok(WriteBack::Applied) => {}
            Ok(WriteBack::Stale) => {
                outcome.error_kind = Some(STALE_ENDPOINT_KIND.to_string());
                return outcome;
            }
            Err(error) => {
                // Entries are stored, but the source's fetch state (etag,
                // last_success_at) is not: report the source as a storage
                // failure.
                tracing::warn!(
                    source_id = task.source_id,
                    "failed to update source success: {error}"
                );
                outcome.error_kind = Some(error.error_kind().to_string());
                outcome.storage_failed = true;
                return outcome;
            }
        }

        outcome.status = IngestSourceStatus::Succeeded;
        outcome
    }
}

/// The `feed_sources` row the write targeted does not exist (anymore).
fn source_row_missing(source_id: i64) -> StorageError {
    StorageError::Integrity {
        table: "feed_sources".to_string(),
        reference: format!("id={source_id}"),
    }
}

/// `error_kind` of a source whose response arrived after config moved it to
/// another endpoint (R2-S12): neither a success nor a storage failure.
const STALE_ENDPOINT_KIND: &str = "endpoint_changed";

/// How a guarded source write-back landed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteBack {
    Applied,
    /// The row exists but no longer has the request's endpoint: the response
    /// is stale and was not recorded (R2-S12).
    Stale,
}

/// Source write-backs return `Ok(false)` when they matched no row. A row
/// whose endpoint differs from the request's has been moved by config
/// (stale response); otherwise nothing was recorded, a storage failure of
/// that source like an `Err`.
async fn write_back(
    ctx: &IngestDeps,
    result: Result<bool, StorageError>,
    source_id: i64,
    endpoint: FeedEndpoint<'_>,
) -> Result<WriteBack, StorageError> {
    if result? {
        return Ok(WriteBack::Applied);
    }
    match ctx.feed_source_repo.find_by_id(source_id).await? {
        Some(row) if row.feed_url != endpoint.feed_url || row.feed_kind != endpoint.feed_kind => {
            tracing::warn!(
                source_id,
                "feed source moved to another endpoint during the request; response not recorded"
            );
            Ok(WriteBack::Stale)
        }
        // Gone, or unchanged yet unmatched: nothing was recorded.
        _ => Err(source_row_missing(source_id)),
    }
}

/// Records a fetch-side failure (fetch error, missing payload, parse error)
/// for the request's endpoint and sets the outcome's `error_kind`
/// (R3E-S12): a response for an endpoint config has since moved is stale —
/// nothing recorded, reported `endpoint_changed` like the 200 / 304 branches;
/// a failed write-back is a storage failure of the source.
async fn record_fetch_failure(
    ctx: &IngestDeps,
    outcome: &mut IngestSourceOutcome,
    endpoint: FeedEndpoint<'_>,
    now: OffsetDateTime,
    message: &str,
    error_kind: &str,
) {
    let source_id = outcome.source_id;
    let written = write_back(
        ctx,
        ctx.feed_source_repo
            .update_after_fetch_failure(source_id, endpoint, now, message, error_kind)
            .await,
        source_id,
        endpoint,
    )
    .await;
    outcome.error_kind = Some(match written {
        Ok(WriteBack::Applied) => error_kind.to_string(),
        Ok(WriteBack::Stale) => STALE_ENDPOINT_KIND.to_string(),
        Err(storage_error) => {
            tracing::warn!(
                source_id,
                "failed to update source failure: {storage_error}"
            );
            outcome.storage_failed = true;
            error_kind.to_string()
        }
    });
}

async fn write_feed_artifact(
    writer: &ArtifactWriter<'_>,
    source_id: i64,
    payload: &[u8],
    charset: Option<TransportCharset>,
) {
    // Without a declared charset the legacy value: replay reads it as "none".
    let content_encoding = charset.map_or_else(
        || "utf-8".to_string(),
        TransportCharset::artifact_content_encoding,
    );
    if let Err(error) = writer
        .write_inline_with_encoding(
            "feed_payload",
            &source_id.to_string(),
            payload,
            &content_encoding,
        )
        .await
    {
        tracing::warn!(source_id, "failed to persist feed artifact: {error}");
    }
}

async fn process_entries(
    ctx: &IngestDeps,
    emitter: &RunEventEmitter<'_>,
    outcome: &mut IngestSourceOutcome,
    source_id: i64,
    now: OffsetDateTime,
    entries: Vec<FeedEntryMeta>,
) -> Result<(), StorageError> {
    let mut uid_dup_hits = Vec::new();
    let mut link_dup_hits = Vec::new();
    let mut insert_error = None;

    for meta in entries {
        outcome.entries_discovered += 1;
        let normalized = match normalize_link(&meta.link_raw) {
            Ok(normalized) => normalized,
            Err(error) => {
                tracing::debug!(
                    source_id,
                    feed_entry_uid = %meta.feed_entry_uid,
                    "skip entry with invalid link: {error}"
                );
                continue;
            }
        };

        let new_entry = NewFeedEntry {
            source_id,
            feed_entry_uid: meta.feed_entry_uid.clone(),
            normalized_link: normalized.normalized,
            link_hash: normalized.link_hash,
            title_raw: meta.title_raw,
            summary_raw: meta.summary_raw,
            published_at: meta.published_at,
            discovered_at: now,
        };

        match ctx.feed_entry_repo.insert_deduplicated(&new_entry).await {
            Ok(FeedEntryInsertOutcome::Inserted(entry_id)) => {
                outcome.entries_inserted += 1;
                tracing::info!(
                    target = "feed_entry.transition",
                    id = entry_id,
                    from = "none",
                    to = "pending_fetch",
                    reason = "ingest_discovered"
                );
            }
            Ok(FeedEntryInsertOutcome::UidDuplicate) => {
                outcome.entries_uid_dup += 1;
                uid_dup_hits.push(json!({ "feed_entry_uid": new_entry.feed_entry_uid }));
            }
            Ok(FeedEntryInsertOutcome::LinkDuplicate) => {
                outcome.entries_link_dup += 1;
                link_dup_hits.push(json!({
                    "feed_entry_uid": new_entry.feed_entry_uid,
                    "link_hash": new_entry.link_hash,
                    "normalized_link": new_entry.normalized_link,
                }));
            }
            Err(error) => {
                tracing::warn!(
                    source_id,
                    feed_entry_uid = %new_entry.feed_entry_uid,
                    "feed entry insert failed: {error}"
                );
                insert_error = Some(error);
                break;
            }
        }
    }

    if !uid_dup_hits.is_empty() || !link_dup_hits.is_empty() {
        emitter
            .emit(
                "entry_dedup_skipped",
                "info",
                Some("feed_entry"),
                None,
                "feed entries skipped by ingest dedup",
                Some(json!({
                    "uid_dup": uid_dup_hits,
                    "link_dup": link_dup_hits,
                })),
            )
            .await;
    }

    match insert_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

impl IngestSummary {
    fn record(&mut self, outcome: IngestSourceOutcome) {
        match outcome.status {
            IngestSourceStatus::Succeeded => self.sources_succeeded += 1,
            IngestSourceStatus::NotModified => self.sources_not_modified += 1,
            IngestSourceStatus::Failed => self.sources_failed += 1,
        }
        if outcome.storage_failed {
            self.sources_storage_failed += 1;
        }
        self.entries_discovered += outcome.entries_discovered;
        self.entries_inserted += outcome.entries_inserted;
        self.entries_uid_dup += outcome.entries_uid_dup;
        self.entries_link_dup += outcome.entries_link_dup;
        if outcome.status == IngestSourceStatus::Failed && self.failure_samples.len() < 32 {
            self.failure_samples.push(outcome);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_outcome(status: IngestSourceStatus) -> IngestSourceOutcome {
        IngestSourceOutcome {
            source_id: 1,
            category_key: "c".to_string(),
            source_key: "s".to_string(),
            status,
            entries_discovered: 0,
            entries_inserted: 0,
            entries_uid_dup: 0,
            entries_link_dup: 0,
            error_kind: None,
            storage_failed: false,
        }
    }

    #[test]
    fn summary_counts_all_outcomes_without_retaining_successes() {
        let mut summary = IngestSummary {
            tasks_panicked: 3,
            ..Default::default()
        };
        for _ in 0..100 {
            let mut outcome = mk_outcome(IngestSourceStatus::Succeeded);
            outcome.entries_discovered = 4;
            outcome.entries_inserted = 2;
            outcome.entries_uid_dup = 1;
            outcome.entries_link_dup = 1;
            summary.record(outcome);
            summary.record(mk_outcome(IngestSourceStatus::NotModified));
            summary.record(mk_outcome(IngestSourceStatus::Failed));
        }
        assert_eq!(summary.sources_succeeded, 100);
        assert_eq!(summary.sources_not_modified, 100);
        assert_eq!(summary.sources_failed, 100);
        assert_eq!(summary.tasks_panicked, 3);
        assert_eq!(summary.entries_discovered, 400);
        assert_eq!(summary.entries_inserted, 200);
        assert_eq!(summary.entries_uid_dup, 100);
        assert_eq!(summary.entries_link_dup, 100);
        assert_eq!(summary.failure_samples.len(), 32);
        assert!(
            summary
                .failure_samples
                .iter()
                .all(|outcome| outcome.status == IngestSourceStatus::Failed)
        );
    }
}
