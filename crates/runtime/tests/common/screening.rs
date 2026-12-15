use super::{Recorder, common, flow, live};
use async_trait::async_trait;
use rss_ai_news_decision::{
    self as d,
    screening::{Action, Mode, Route, Screening, Workflow},
};
use rss_ai_news_runtime::{
    CategoryPlan, DecisionRunDeps, DecisionRunSettings, RunMeta, flows::screening::ScreeningPlan,
};
use rss_ai_news_storage::{
    DecisionExecution, DecisionIdentity, DecisionResultRepo, StoragePool,
    repo::screening::ScreeningRepo,
};
use sqlx::SqlitePool;
use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

struct Jev {
    calls: AtomicU32,
    limited: bool,
}
#[async_trait]
impl d::DecisionClient for Jev {
    async fn decide(&self, request: &d::DecisionRequest<'_>, _deadline: Instant) -> d::Exchange {
        assert_ne!(request.title, "news");
        self.calls.fetch_add(1, Ordering::SeqCst);
        let result = if self.limited {
            Err(d::DecisionError::RateLimited {
                retry_after_seconds: Some(10),
            })
        } else {
            Ok(d::DecisionResponse {
                execution: d::Execution {
                    provider: d::Provider::Jev,
                    requested_model: "jev-latest".into(),
                    reported_model: "jev-1.14.0".into(),
                    routing_model: None,
                },
                answers: vec![
                    d::QuestionAnswer {
                        id: "q_keep".into(),
                        answer: d::DecisionAnswer::Noul {
                            p_yes: 0.05,
                            top_probability: None,
                        },
                    },
                    d::QuestionAnswer {
                        id: "q_importance".into(),
                        answer: d::DecisionAnswer::Score {
                            expected: 0.,
                            probabilities: vec![1., 0., 0., 0., 0.],
                            top_probability: None,
                            spread_confidence: d::SpreadConfidence {
                                kind: d::SpreadKind::JevScore,
                                value: 1.,
                            },
                        },
                    },
                ],
                usage: d::Usage {
                    input_tokens: 9,
                    state: d::StateTruncation::NotApplicable,
                },
            })
        };
        d::Exchange {
            result,
            sent: Some(d::SentState {
                state_sha256: d::screening::input_sha256(request.title, request.body),
                body_chars: 4,
                body_truncated: false,
            }),
            raw: None,
        }
    }
}

fn plan(pool: &SqlitePool, client: Arc<Jev>, max: u32) -> ScreeningPlan {
    let questions = vec![
        d::QuestionSpec {
            id: "q_keep".into(),
            instructions: "Keep?".into(),
            kind: d::QuestionKind::Noul {
                yes: None,
                no: None,
            },
        },
        d::QuestionSpec {
            id: "q_importance".into(),
            instructions: "Rate?".into(),
            kind: d::QuestionKind::Score {
                levels: ["a", "b", "c", "d", "e"].map(str::to_owned).to_vec(),
            },
        },
    ];
    let repo = Arc::new(DecisionResultRepo::new_with_storage(StoragePool::Sqlite(
        pool.clone(),
    )));
    let key = "jev:jev-latest".to_string();
    let deps = DecisionRunDeps {
        run: RunMeta::default(),
        client,
        endpoint_origin: "https://example.test".into(),
        execution_key: key.clone(),
        settings: DecisionRunSettings {
            concurrency: 1,
            max_state_chars: 500,
            lease_seconds: 60,
            max_attempts: 3,
            request_timeout: Duration::from_secs(1),
            raw_response: d::RawResponsePolicy::Never,
            raw_response_ttl_days: 1,
        },
        execution: DecisionExecution {
            provider: "jev".into(),
            requested_model: "jev-latest".into(),
            laya_max_len: None,
        },
        decision_repo: repo.clone(),
        event_repo: repo,
    };
    ScreeningPlan {
        max_state_chars: 500,
        repo: ScreeningRepo(StoragePool::Sqlite(pool.clone())),
        policy: Screening {
            workflow: Workflow::JevGate,
            mode: Mode::Enforce,
            jev_max_requests: Some(max),
            routes: vec![Route {
                name: "research".into(),
                sources: vec!["source-one".into(), "source-two".into()],
                action: Action::Gate,
                max_keep_probability: None,
                max_upper_mass: None,
                k: None,
                period_hours: None,
            }],
            ..Default::default()
        },
        category: Arc::new(CategoryPlan {
            identity: DecisionIdentity {
                category_key: "ai".into(),
                policy_version: d::policy_version(&questions, 500),
                execution_key: key,
            },
            canonical_policy_json: d::canonical_policy(&questions, 500),
            questions,
        }),
        client: Some(Arc::new(deps)),
    }
}

#[tokio::test]
async fn directed_jev_shares_the_decision_lease_and_preserves_unrouted_news() {
    for limited in [false, true] {
        let (_path, pool) = common::make_test_pool().await;
        for id in ["one", "two", "news"] {
            common::seed_persisted_article(&pool, id, id, "body").await;
        }
        let client = Arc::new(Jev {
            calls: AtomicU32::new(0),
            limited,
        });
        let recorder = Arc::new(Recorder::default());
        let f = flow(&pool, recorder.clone()).with_screening(Some(plan(
            &pool,
            client.clone(),
            if limited { 3 } else { 1 },
        )));
        let mut opts = live();
        opts.task_gen_batch_size = 3;
        let result = f.run(opts.clone()).await;
        assert_eq!(result.task_gen.list_error, None);
        assert_eq!(result.task_gen.insert_failed, 0);
        assert_eq!(result.task_gen.screened_out, 2);
        assert_eq!(result.task_gen.inserted, 1);
        assert_eq!(result.process.succeeded, 1);
        assert_eq!(recorder.calls.lock().unwrap().len(), 1);
        let reasons: Vec<String> =
            sqlx::query_scalar("SELECT reason FROM screening_outcomes ORDER BY article_id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            reasons,
            if limited {
                ["rate_limited", "rate_limited", "route_llm"]
            } else {
                ["rejectable", "budget", "route_llm"]
            }
        );
        let row: (String, i64) = sqlx::query_as(
            "SELECT state,attempt_count FROM decision_results WHERE lease_owner IS NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            row,
            if limited {
                ("pending".into(), 0)
            } else {
                ("succeeded".into(), 1)
            }
        );
        assert_eq!(f.task_gen(&opts).await.scanned, 0);
        assert_eq!(client.calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn running_jev_defers_without_spending_the_batch_and_reclaims_expired_work() {
    for attempts in [1, 3] {
        let (_path, pool) = common::make_test_pool().await;
        let article = common::seed_persisted_article(&pool, "one", "one", "body").await;
        let client = Arc::new(Jev {
            calls: AtomicU32::new(0),
            limited: false,
        });
        let p = plan(&pool, client.clone(), 1);
        let key = &p.category.identity;
        p.client
            .as_ref()
            .unwrap()
            .decision_repo
            .upsert_policy(
                &key.policy_version,
                &p.category.canonical_policy_json,
                time::OffsetDateTime::now_utc(),
            )
            .await
            .unwrap();
        sqlx::query("INSERT INTO decision_results(article_id,category_key,policy_version,execution_key,provider,requested_model,state,attempt_count,lease_owner,lease_expires_at)
          VALUES (?, 'ai', ?, ?, 'jev','jev-latest','running',?,'shadow','2099-01-01T00:00:00Z')")
          .bind(article).bind(&key.policy_version).bind(&key.execution_key).bind(attempts)
          .execute(&pool).await.unwrap();
        let f = flow(&pool, Arc::new(Recorder::default())).with_screening(Some(p));
        let mut opts = live();
        opts.task_gen_batch_size = 1;
        let s = f.task_gen(&opts).await;
        assert_eq!((s.screened_out, s.inserted, s.insert_failed), (0, 0, 0));
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT state FROM articles")
                .fetch_one(&pool)
                .await
                .unwrap(),
            "persisted"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM screening_outcomes")
                .fetch_one(&pool)
                .await
                .unwrap(),
            0
        );
        common::seed_persisted_article(&pool, "news", "news", "body").await;
        assert_eq!(f.task_gen(&opts).await.inserted, 1);
        assert_eq!(client.calls.load(Ordering::SeqCst), 0);
        sqlx::query("UPDATE decision_results SET lease_expires_at='2000-01-01T00:00:00Z'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(f.task_gen(&opts).await.screened_out, 1);
        let row:(String,i64,String)=sqlx::query_as("SELECT d.state,d.attempt_count,s.reason FROM decision_results d JOIN screening_outcomes s ON d.id=s.decision_result_id WHERE d.lease_owner IS NULL")
          .fetch_one(&pool).await.unwrap();
        if attempts == 1 {
            assert_eq!(row, ("succeeded".into(), 2, "rejectable".into()));
            assert_eq!(client.calls.load(Ordering::SeqCst), 1);
        } else {
            assert_eq!(row, ("failed".into(), 3, "failed".into()));
            assert_eq!(client.calls.load(Ordering::SeqCst), 0);
        }
    }
}
