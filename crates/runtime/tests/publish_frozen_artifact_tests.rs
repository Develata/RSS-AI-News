mod common;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use common::{
    app_config, insert_config_rule, make_test_pool, publish_deps, seed_ai_succeeded_article,
};
use rss_ai_news_config::RetentionPolicy;
use rss_ai_news_domain::{
    Score0To100,
    dto::publish::{RemoteBlob, RenderedReport},
};
use rss_ai_news_publish::{
    LocalFsTarget, PublishError, PublishTarget, PublishedArtifact, git_blob_sha,
};
use rss_ai_news_runtime::{
    PublishFlow, PublishFreezeOptions, PublishFreezeStatus, PublishInitOptions, PublishInitOutcome,
    PublishRemoteBatchItemOptions, PublishRemoteBatchOptions, PublishRemoteStatus,
    PublishRenderOptions, PublishRenderStatus, PublishStoreLocalOptions, PublishStoreLocalStatus,
};
use sqlx::SqlitePool;
use time::OffsetDateTime;

const IDENTITY: &str = "owner/repo:main";
const PATH: &str = "original/ai.md";
const MARKDOWN: &str = "原模板 / 日报 / 原始分类\n原文标题\n";

#[derive(Default)]
struct Remote {
    writes: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl PublishTarget for Remote {
    fn target_identity(&self) -> Option<String> {
        Some(IDENTITY.into())
    }
    fn remote_path(&self, relative_path: &str) -> Option<String> {
        Some(format!("archive/{relative_path}"))
    }
    fn receipt_target(&self, path: &str) -> Option<String> {
        Some(format!("{IDENTITY}/{path}"))
    }
    fn remote_blob(&self, report: &RenderedReport) -> Option<RemoteBlob> {
        Some(RemoteBlob {
            path: self.remote_path(&report.relative_path)?,
            blob_sha: git_blob_sha(report.markdown_content.as_bytes()),
        })
    }
    fn batch_is_atomic(&self) -> bool {
        true
    }
    async fn publish(&self, report: &RenderedReport) -> Result<PublishedArtifact, PublishError> {
        let path = self.remote_path(&report.relative_path).unwrap();
        self.writes
            .lock()
            .unwrap()
            .push((path.clone(), report.markdown_content.clone()));
        Ok(PublishedArtifact {
            local_path: None,
            remote_target: self.receipt_target(&path),
            commit_sha: Some("1234567890abcdef1234567890abcdef12345678".into()),
        })
    }
}

struct Fixture {
    flow: PublishFlow,
    pool: SqlitePool,
    id: i64,
    root: PathBuf,
    remote: Arc<Remote>,
}

impl Fixture {
    async fn rendered() -> Self {
        let (root, pool) = make_test_pool().await;
        let local = Arc::new(LocalFsTarget::new(root.join("reports")));
        let remote = Arc::new(Remote::default());
        let mut app = app_config(RetentionPolicy::Always, 1);
        app.publish.template.report_template =
            "原模板 / {title} / {category_display_name}\n{items}".into();
        app.publish.template.item_template = "{item_title}\n".into();
        let original = PublishFlow::new(Arc::new(publish_deps(
            pool.clone(),
            Arc::new(app.clone()),
            local.clone(),
            Some(remote.clone()),
        )));
        let init = PublishInitOptions {
            category_key: "ai".into(),
            report_date: "2026-04-28".into(),
            target_timezone: "UTC".into(),
            render_version: insert_config_rule(&pool).await,
            selection_policy_version: insert_config_rule(&pool).await,
            remote_target: Some(IDENTITY.into()),
        };
        let render = PublishRenderOptions {
            category_display_name: "原始分类".into(),
            report_title: "日报".into(),
            generated_at: OffsetDateTime::UNIX_EPOCH,
            path_template: Some("original/{category_key}.md".into()),
        };
        let PublishInitOutcome::Created {
            publish_record_id: id,
        } = original
            .init_with_render_options(init, &render)
            .await
            .unwrap()
        else {
            panic!("expected a new record")
        };
        seed_ai_succeeded_article(&pool, "ai", "exact", "原文标题", "body", "summary", 88, 1).await;
        let freeze = original
            .freeze_record(
                id,
                PublishFreezeOptions {
                    category_key: "ai".into(),
                    max_items: 1.try_into().unwrap(),
                    min_importance_score: Score0To100::try_from(0).unwrap(),
                    include_unscored: false,
                    ai_enabled: true,
                    candidate_window_hours: 0,
                    excerpt_max_chars: 240,
                    path_template: render.path_template,
                },
            )
            .await;
        assert_eq!(freeze.status, PublishFreezeStatus::Frozen);

        app.publish.template.report_template = "替换后的模板".into();
        let flow = PublishFlow::new(Arc::new(publish_deps(
            pool.clone(),
            Arc::new(app),
            local,
            Some(remote.clone()),
        )));
        let changed = PublishRenderOptions {
            category_display_name: "新分类".into(),
            report_title: "新标题".into(),
            generated_at: OffsetDateTime::now_utc(),
            path_template: Some("different.md".into()),
        };
        assert_eq!(
            flow.render_record(id, changed).await.status,
            PublishRenderStatus::Rendered
        );
        let (path, bytes): (String, Vec<u8>) = sqlx::query_as(
            "SELECT relative_path, markdown_content FROM publish_render_artifacts WHERE publish_record_id = ?",
        ).bind(id).fetch_one(&pool).await.unwrap();
        assert_eq!(path, PATH);
        assert_eq!(bytes, MARKDOWN.as_bytes());
        // Deliberately corrupt the old rerender source after the canonical artifact is sealed.
        sqlx::query(
            "UPDATE publish_items SET frozen_title='重渲染会用错的标题' WHERE publish_record_id=?",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        Self {
            flow,
            pool,
            id,
            root,
            remote,
        }
    }

    fn assert_delivered(&self) {
        assert_eq!(
            std::fs::read(self.root.join("reports").join(PATH)).unwrap(),
            MARKDOWN.as_bytes()
        );
        assert_eq!(
            *self.remote.writes.lock().unwrap(),
            [(format!("archive/{PATH}"), MARKDOWN.into())]
        );
        assert!(!self.root.join("reports/different.md").exists());
    }
}

#[tokio::test]
async fn exact_resume_delivers_the_sealed_remote_report_once_and_returns_its_receipt_on_repeat() {
    let f = Fixture::rendered().await;
    let receipt = f.flow.resume_record(f.id).await.unwrap();
    assert_eq!(
        (
            receipt.started_from.as_str(),
            receipt.outcome,
            receipt.items
        ),
        ("rendered", "resumed", 1)
    );
    assert_eq!(receipt.record.state, "published_remote");
    let repeated = f.flow.resume_record(f.id).await.unwrap();
    assert_eq!(repeated.outcome, "already_published");
    assert_eq!(receipt.record.commit_sha, repeated.record.commit_sha);
    f.assert_delivered();
}

#[tokio::test]
async fn batch_delivers_the_same_sealed_report_as_local_store() {
    let f = Fixture::rendered().await;
    let local = f
        .flow
        .store_local_record(
            f.id,
            PublishStoreLocalOptions {
                category_display_name: "changed".into(),
                report_title: "changed".into(),
                generated_at: OffsetDateTime::now_utc(),
                path_template: Some("different.md".into()),
            },
        )
        .await;
    assert_eq!(local.status, PublishStoreLocalStatus::StoredLocal);
    let batch = f
        .flow
        .publish_remote_batch(PublishRemoteBatchOptions {
            items: vec![PublishRemoteBatchItemOptions {
                publish_record_id: f.id,
                category_display_name: "changed".into(),
                report_title: "changed".into(),
                generated_at: OffsetDateTime::now_utc(),
                path_template: Some("different.md".into()),
            }],
        })
        .await;
    assert_eq!(batch.items[0].status, PublishRemoteStatus::PublishedRemote);
    f.assert_delivered();
}

#[tokio::test]
async fn ambiguity_appearing_after_exact_preflight_prevents_the_remote_send() {
    let f = Fixture::rendered().await;
    sqlx::query(r#"CREATE TRIGGER concurrent_unknown AFTER UPDATE OF state ON publish_records
        WHEN OLD.state = 'rendered' AND NEW.state = 'stored_local'
        BEGIN UPDATE publish_records SET last_error_kind='remote_write_unverified',
          unverified_write_path='archive/original/ai.md', unverified_write_blob_shas='1234567890abcdef1234567890abcdef12345678' WHERE id=NEW.id; END"#).execute(&f.pool).await.unwrap();
    let result = f.flow.resume_record(f.id).await;
    assert!(
        result
            .err()
            .expect("must defer")
            .to_string()
            .contains("remote_write_unverified")
    );
    let row: (String,String,String,i64) = sqlx::query_as("SELECT state,last_error_kind,unverified_write_blob_shas,stage_attempt_count FROM publish_records WHERE id=?").bind(f.id).fetch_one(&f.pool).await.unwrap();
    assert_eq!(
        row,
        (
            "stored_local".into(),
            "remote_write_unverified".into(),
            "1234567890abcdef1234567890abcdef12345678".into(),
            0
        )
    );
    assert!(f.remote.writes.lock().unwrap().is_empty());
}
