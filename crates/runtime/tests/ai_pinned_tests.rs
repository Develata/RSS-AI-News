mod common;

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use rss_ai_news_ai::{AiClient, AiError, AiResponse, AiTask, client::request_body};
use rss_ai_news_config::RetentionPolicy;
use rss_ai_news_domain::{Score0To100, dto::ai::ReasoningEffort};
use rss_ai_news_runtime::{
    AiRunFlow, AiRunOptions, BackfillAiOptions, BackfillFlow, flows::backfill::BackfillInputOptions,
};
use rss_ai_news_storage::{RuleVersionRepo, RuleVersionRepository};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

const ENDPOINT: &str = "http://127.0.0.1:8888/v1/chat/completions";

#[derive(Default)]
struct Recorder {
    endpoint: Option<&'static str>,
    timeout: u64,
    calls: Mutex<Vec<serde_json::Value>>,
    errors: Mutex<VecDeque<AiError>>,
}

#[async_trait]
impl AiClient for Recorder {
    fn endpoint(&self) -> Option<&str> {
        self.endpoint
    }
    fn timeout(&self) -> Option<Duration> {
        Some(Duration::from_secs(self.timeout))
    }
    async fn invoke(&self, task: &AiTask) -> Result<AiResponse, AiError> {
        self.calls.lock().unwrap().push(request_body(task));
        if let Some(error) = self.errors.lock().unwrap().pop_front() {
            return Err(error);
        }
        Ok(AiResponse {
            article_ai_result_id: task.article_ai_result_id,
            raw_response:
                r#"{"keep_decision":true,"importance_score":75,"summary":"ok","tags":[]}"#.into(),
            usage: None,
            latency_ms: 1,
        })
    }
}

fn live() -> AiRunOptions {
    AiRunOptions {
        task_gen_batch_size: 1,
        process_batch_size: 1,
        max_attempts: 3,
        prompt_template: "changed {title}".into(),
        model_id: "other".into(),
        fallback_models: vec![],
        max_input_chars: 1,
        max_tokens: 100,
        temperature: 0.8,
        reasoning_effort: None,
        min_importance_score: Score0To100::try_new(80).unwrap(),
        max_batches: 1,
        category_key: "ai".into(),
        prompt_version: 1,
        output_schema_version: 1,
        candidate_window_hours: 0,
    }
}

fn flow(pool: &SqlitePool, client: Arc<Recorder>) -> AiRunFlow {
    let app = Arc::new(common::app_config(RetentionPolicy::Always, 1));
    AiRunFlow::new(Arc::new(common::ai_deps(pool.clone(), app, client)))
}

async fn enqueue(pool: &SqlitePool) -> i64 {
    let article = common::seed_persisted_article(pool, "frozen-1", "初稿", "正文📰剩余").await;
    let mut input = BackfillInputOptions {
        template: "{category_key}/{title}/{body_text}".into(),
        fallback_models: vec![" primary ".into(), " spare ".into(), "spare".into()],
        max_input_chars: 3,
        max_tokens: 333,
        temperature: 0.25,
        reasoning_effort: Some(ReasoningEffort::Low),
        endpoint_sha256: None,
    };
    input.endpoint_sha256 =
        Some(BackfillInputOptions::endpoint_digest("http://127.0.0.1:8888/v1").unwrap());
    let result = BackfillFlow::new(Arc::new(common::backfill_deps(pool.clone())))
        .ai(BackfillAiOptions {
            category_key: "ai".into(),
            date_from: None,
            date_to: None,
            batch_size: 1,
            new_prompt_version_tag: "frozen".into(),
            new_prompt_version_description: "experiment".into(),
            model_id: "primary".into(),
            output_schema_version: 1,
            input,
        })
        .await
        .unwrap();
    assert_eq!(result.ai_tasks_inserted, 1);
    sqlx::query("UPDATE articles SET title='changed',body_text='changed' WHERE id=?")
        .bind(article)
        .execute(pool)
        .await
        .unwrap();
    article
}

#[tokio::test]
async fn pinned_attempts_reconstruct_the_same_requests_and_apply_the_current_threshold() {
    let (_dir, pool) = common::make_test_pool().await;
    let article = enqueue(&pool).await;
    let client = Arc::new(Recorder {
        endpoint: Some(ENDPOINT),
        errors: Mutex::new(VecDeque::from([
            AiError::HttpTimeout { seconds: 1 },
            AiError::HttpStatus {
                code: 503,
                message: "down".into(),
            },
            AiError::ModelUnavailable {
                message: "unavailable".into(),
            },
        ])),
        ..Default::default()
    });
    let mut first = live();
    first.min_importance_score = Score0To100::try_new(40).unwrap();
    let run = flow(&pool, client.clone()).run(first).await;
    assert_eq!(run.process.retryable_failed, 1);
    let run = flow(&pool, client.clone()).run(live()).await;
    assert_eq!(run.process.succeeded, 1);
    let third = flow(&pool, client.clone()).run(live()).await;
    assert_eq!(third.process.claimed, 0);
    let rows=sqlx::query_as::<_,(i64,i64,String,String,String,i64)>("SELECT attempt_count,model_index,model_id,request_sha256,outcome,min_importance_score FROM ai_backfill_attempts ORDER BY attempt_count,model_index").fetch_all(&pool).await.unwrap();
    let result=sqlx::query_as::<_,(String,String,String)>("SELECT a.state,r.model_id,r.effective_model_id FROM article_ai_results r JOIN articles a ON a.id=r.article_id WHERE a.id=?").bind(article).fetch_one(&pool).await.unwrap();
    assert_eq!(result, ("ai_done".into(), "primary".into(), "spare".into()));
    let calls = client.calls.lock().unwrap();
    assert_eq!(calls.len(), 4);
    assert_eq!(rows.len(), 4);
    assert_eq!(&calls[..2], &calls[2..]);
    for (i, (request, (attempt, index, model, digest, outcome, threshold))) in
        calls.iter().zip(rows).enumerate()
    {
        assert_eq!((attempt, index), (1 + i as i64 / 2, i as i64 % 2));
        assert_eq!(threshold, if i < 2 { 40 } else { 80 });
        assert_eq!(
            outcome,
            ["unknown", "http_status", "model_unavailable", "succeeded"][i]
        );
        assert_eq!(model, ["primary", "spare"][i % 2]);
        assert_eq!(request["model"], model);
        assert_eq!(request["messages"][1]["content"], "ai/初稿/正文📰");
        assert_eq!(request["max_tokens"], 333);
        assert_eq!(request["temperature"], 0.25);
        assert_eq!(request["reasoning_effort"], "low");
        assert_eq!(
            digest,
            hex::encode(Sha256::digest(serde_json::to_vec(request).unwrap()))
        );
    }
}

#[tokio::test]
async fn held_backfill_yields_to_live_tasks_then_recovers_after_route_budget_and_input_repair() {
    let (_dir, pool) = common::make_test_pool().await;
    let article = enqueue(&pool).await;
    common::seed_persisted_article(&pool, "normal-2", "ordinary", "ok").await;
    let wrong = Arc::new(Recorder::default());
    let mixed = flow(&pool, wrong.clone()).run(live()).await;
    assert_eq!(
        (
            mixed.process.input_blocked,
            mixed.process.succeeded,
            mixed.process.batches_executed
        ),
        (1, 1, 1)
    );
    assert_eq!(wrong.calls.lock().unwrap()[0]["model"], "other");
    // Also reject exact saturation: two 15s hops in a 30s lease leave
    // no time for receipts. Held tasks must remain recoverable.
    for timeout in [20, 15] {
        let slow = Arc::new(Recorder {
            endpoint: Some(ENDPOINT),
            timeout,
            ..Default::default()
        });
        let held = flow(&pool, slow.clone()).run(live()).await;
        assert_eq!(held.process.input_blocked, 1);
        assert!(held.process.blocked_samples[0].1.contains("lease"));
        assert!(slow.calls.lock().unwrap().is_empty());
    }
    let fast = Arc::new(Recorder {
        endpoint: Some(ENDPOINT),
        timeout: 10,
        ..Default::default()
    });
    let original: String =
        sqlx::query_scalar("SELECT input_json FROM article_ai_results WHERE article_id=?")
            .bind(article)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("UPDATE article_ai_results SET input_json='{}' WHERE article_id=?")
        .bind(article)
        .execute(&pool)
        .await
        .unwrap();
    for _ in 0..2 {
        let held = flow(&pool, fast.clone()).run(live()).await;
        assert_eq!(held.process.input_blocked, 1);
        assert_eq!(held.process.claimed, 0);
    }
    assert!(fast.calls.lock().unwrap().is_empty());
    sqlx::query("UPDATE article_ai_results SET input_json=? WHERE article_id=?")
        .bind(original)
        .bind(article)
        .execute(&pool)
        .await
        .unwrap();
    let recovered = flow(&pool, fast.clone()).run(live()).await;
    assert_eq!(
        (recovered.process.input_blocked, recovered.process.succeeded),
        (0, 1)
    );
    assert_eq!(fast.calls.lock().unwrap().len(), 1);
    let count:i64=sqlx::query_scalar("SELECT COUNT(*) FROM article_ai_results WHERE state='succeeded' AND attempt_count=1 AND input_block_reason IS NULL").fetch_one(&pool).await.unwrap();
    assert_eq!(count, 2);
}

#[tokio::test]
async fn an_old_active_experiment_cannot_supply_live_task_identity() {
    let (_dir, pool) = common::make_test_pool().await;
    let repo = RuleVersionRepo::new(pool.clone());
    let historical = repo
        .get_or_create(
            "prompt",
            "default",
            "default prompt version",
            &"a".repeat(64),
        )
        .await
        .unwrap();
    let live = repo.live_prompt_version().await.unwrap();
    assert_ne!(historical, live);
    assert_eq!(repo.live_prompt_version().await.unwrap(), live);
    let rule = repo.active_rule("prompt").await.unwrap().unwrap();
    assert_eq!((rule.id, rule.payload_sha256), (historical, "a".repeat(64)));
}

#[tokio::test]
async fn missing_input_cannot_turn_an_experiment_into_a_live_call() {
    let (_dir, pool) = common::make_test_pool().await;
    enqueue(&pool).await;
    // Simulate a partial import restoring only the ordinary task columns.
    // The version still identifies an experiment, even without either input field.
    sqlx::query(
        "UPDATE article_ai_results SET input_origin='live', input_json=NULL, input_sha256=NULL",
    )
    .execute(&pool)
    .await
    .unwrap();
    let client = Arc::new(Recorder::default());
    for window in [0, 24] {
        let mut opts = live();
        opts.candidate_window_hours = window;
        let summary = flow(&pool, client.clone()).process_ai_tasks(&opts).await;
        assert!(
            client.calls.lock().unwrap().is_empty(),
            "unexpected live call"
        );
        assert_eq!((summary.input_blocked, summary.claimed), (1, 0));
        let held: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM article_ai_results WHERE state='pending' AND attempt_count=0
             AND lease_owner IS NULL AND input_block_reason IS NOT NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(held, 1);
    }
}

#[tokio::test]
async fn failed_attempt_journal_distinguishes_no_send_from_lost_response_receipt() {
    for (trigger, expected_calls) in [
        (
            "CREATE TRIGGER journal_error BEFORE INSERT ON ai_backfill_attempts
             BEGIN SELECT RAISE(ABORT,'fixture'); END",
            0,
        ),
        (
            "CREATE TRIGGER journal_error BEFORE UPDATE ON ai_backfill_attempts
             BEGIN SELECT RAISE(ABORT,'fixture'); END",
            1,
        ),
    ] {
        let (_dir, pool) = common::make_test_pool().await;
        enqueue(&pool).await;
        let client = Arc::new(Recorder {
            endpoint: Some(ENDPOINT),
            ..Default::default()
        });
        sqlx::query(trigger).execute(&pool).await.unwrap();
        let failed = flow(&pool, client.clone()).run(live()).await;
        assert_eq!(failed.process.release_failed, 1);
        assert_eq!(failed.process.succeeded, 0);
        assert_eq!(client.calls.lock().unwrap().len(), expected_calls);
        let attempts = sqlx::query_scalar::<_, String>("SELECT outcome FROM ai_backfill_attempts")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(attempts, vec!["unknown"; expected_calls]);
        let state: String = sqlx::query_scalar("SELECT state FROM article_ai_results")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(state, "running");
        sqlx::query("DROP TRIGGER journal_error")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            flow(&pool, client.clone())
                .run(live())
                .await
                .process
                .claimed,
            0
        );
        sqlx::query("UPDATE article_ai_results SET lease_expires_at='2000-01-01T00:00:00Z'")
            .execute(&pool)
            .await
            .unwrap();
        let recovered = flow(&pool, client.clone()).run(live()).await;
        assert_eq!(recovered.process.succeeded, 1);
        assert_eq!(client.calls.lock().unwrap().len(), expected_calls + 1);
        let successes = sqlx::query_scalar::<_, i64>(
            "SELECT attempt_count FROM ai_backfill_attempts WHERE outcome='succeeded'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(successes, [2]);
    }
}

#[tokio::test]
async fn only_the_builtin_legacy_prompt_runs_alongside_hash_only_experiments() {
    let (_dir, pool) = common::make_test_pool().await;
    let article = common::seed_persisted_article(&pool, "older", "title", "body").await;
    let repo = RuleVersionRepo::new(pool.clone());
    let builtin = repo.live_prompt_version().await.unwrap();
    let custom = repo
        .get_or_create("prompt", "custom", "custom", "0")
        .await
        .unwrap();
    for version in [custom, builtin] {
        sqlx::query("INSERT INTO article_ai_results(article_id,prompt_version,output_schema_version,model_id)
            VALUES (?,?,1,'original')").bind(article).bind(version).execute(&pool).await.unwrap();
    }
    let client = Arc::new(Recorder::default());
    let processed = flow(&pool, client.clone()).process_ai_tasks(&live()).await;
    assert_eq!((processed.input_blocked, processed.succeeded), (1, 1));
    let calls = client.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["model"], "original");
    assert_eq!(calls[0]["messages"][1]["content"], "changed title");
}

#[path = "common/screening.rs"]
mod screening;

#[tokio::test]
async fn expiry_while_waiting_for_the_sqlite_writer_cancels_registration() {
    use rss_ai_news_storage::{
        ArticleAiResultRepo, ClaimedAiResult,
        repo::ai_input::{AiInputRepository, Attempt},
    };
    let (_dir, pool) = common::make_test_pool().await;
    enqueue(&pool).await;
    sqlx::query("UPDATE article_ai_results SET state='running',lease_owner='owner',lease_expires_at='2026-10-01T01:00:00Z',attempt_count=1")
      .execute(&pool).await.unwrap();
    let task=sqlx::query_as::<_,ClaimedAiResult>("SELECT id,article_id,prompt_version,output_schema_version,model_id,input_origin,attempt_count FROM article_ai_results")
        .fetch_one(&pool).await.unwrap();
    let repo = ArticleAiResultRepo::new(pool.clone());
    let proof = repo.stored_input(task.id).await.unwrap();
    let input: serde_json::Value =
        serde_json::from_str(proof.input_json.as_ref().unwrap()).unwrap();
    let lock = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let expired = std::sync::atomic::AtomicBool::new(false);
    let clock = || {
        if expired.load(std::sync::atomic::Ordering::SeqCst) {
            time::macros::datetime!(2026-10-01 01:00 UTC)
        } else {
            time::macros::datetime!(2026-10-01 00:59 UTC)
        }
    };
    let attempt = Attempt {
        proof: &proof,
        category_key: "ai",
        clock: &clock,
        required_lease: Duration::from_secs(1),
        model_index: 1,
        model_id: "spare",
        request_sha256: input["requests"][1].as_str().unwrap(),
        min_importance_score: 80,
    };
    let (admitted, ()) = tokio::join!(biased;
        repo.begin_attempt(&task,"owner",&attempt),
        async {
            tokio::task::yield_now().await;
            expired.store(true,std::sync::atomic::Ordering::SeqCst);
            lock.commit().await.unwrap();
        }
    );
    assert!(admitted.unwrap().is_none());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM ai_backfill_attempts")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
}
