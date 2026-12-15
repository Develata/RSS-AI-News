//! 单条 AI 任务的执行机制：模型链尝试、invoke + 写 artifact + parse + 构造 outcome。
//! release（成功 / 失败回写）在 [`super::release`]。

use std::sync::Arc;

use rss_ai_news_ai::{AiError, AiResponse, AiTask, ParsedResponse, parse_response};
use rss_ai_news_domain::error::ClassifiedError;
use rss_ai_news_storage::{AiSuccessOutcome, ClaimedAiResult, repo::ai_input::Attempt};
use serde_json::json;

use crate::artifact::ArtifactWriter;
use crate::context::AiDeps;
use crate::events::RunEventEmitter;

use super::release::{
    finish_ai_failure, finish_ai_success, release_permanent_ai_failure,
    release_retryable_ai_failure,
};
use super::{
    AiRunOptions, AiTaskOutcome, AiTaskStatus,
    pinned::{self, Prepared, Resolution},
    release::{NotApplied, release_not_applied},
};

pub(super) fn blocked(task: &ClaimedAiResult, reason: &str) -> AiTaskOutcome {
    AiTaskOutcome {
        article_ai_result_id: task.id,
        article_id: task.article_id,
        status: AiTaskStatus::InputBlocked,
        article_advance: None,
        error_kind: Some(reason.into()),
        storage_failed: false,
    }
}

pub(super) async fn process_one(
    ctx: Arc<AiDeps>,
    owner: String,
    claimed: ClaimedAiResult,
    opts: Arc<AiRunOptions>,
    metrics: Option<rss_ai_news_observability::SharedMetrics>,
) -> AiTaskOutcome {
    let emitter = RunEventEmitter {
        run_id: &ctx.run.run_id,
        stage: "ai_run",
        repo: ctx.event_repo.as_ref(),
    };
    let Prepared {
        mut task,
        models: chain,
        journal,
    } = match pinned::resolve(&ctx, &claimed, &opts).await {
        Ok(Resolution::Pinned(prepared)) => prepared,
        Ok(Resolution::Blocked(reason)) => {
            return match ctx
                .ai_result_repo
                .hold_input(&claimed, &owner, reason)
                .await
            {
                Ok(true) => blocked(&claimed, reason),
                Ok(false) => {
                    release_not_applied(&emitter, &claimed, "hold", NotApplied::LeaseLost).await
                }
                Err(error) => {
                    release_not_applied(&emitter, &claimed, "hold", NotApplied::Storage(&error))
                        .await
                }
            };
        }
        Err(error) => {
            return release_not_applied(
                &emitter,
                &claimed,
                "load_input",
                NotApplied::Storage(&error),
            )
            .await;
        }
        Ok(Resolution::Live) => match prepare_live(&ctx, &emitter, &owner, &claimed, &opts).await {
            Ok(input) => input,
            Err(outcome) => return outcome,
        },
    };
    let mut attempts: Vec<serde_json::Value> = Vec::with_capacity(chain.len());
    let mut last_error: Option<AiError> = None;

    for (attempt_index, model) in chain.iter().enumerate() {
        task.model_id.clone_from(model);
        if let Some(journal) = &journal {
            let attempt = Attempt {
                model_index: attempt_index as i64,
                model_id: model,
                request_sha256: &journal.requests[attempt_index],
                proof: &journal.proof,
                category_key: &task.category_key,
                clock: ctx.clock.as_ref(),
                required_lease: ctx
                    .ai_client
                    .timeout()
                    .unwrap_or_default()
                    .saturating_add(pinned::RECEIPT_ALLOWANCE),
                min_importance_score: i32::from(opts.min_importance_score.get()),
            };
            match ctx
                .ai_result_repo
                .begin_attempt(&claimed, &owner, &attempt)
                .await
            {
                Ok(Some(deadline)) if attempt.has_time(deadline, (ctx.clock)()) => {}
                Ok(admission) => {
                    // Commit itself can outlive the lease. This hop has not
                    // entered the client, so a committed receipt is not ambiguous.
                    if admission.is_some()
                        && let Err(error) = ctx
                            .ai_result_repo
                            .finish_attempt(&claimed, attempt_index as i64, "not_sent")
                            .await
                    {
                        return release_not_applied(
                            &emitter,
                            &claimed,
                            "finish_attempt",
                            NotApplied::Storage(&error),
                        )
                        .await;
                    }
                    return release_not_applied(
                        &emitter,
                        &claimed,
                        "begin_attempt",
                        NotApplied::LeaseLost,
                    )
                    .await;
                }
                Err(error) => {
                    return release_not_applied(
                        &emitter,
                        &claimed,
                        "begin_attempt",
                        NotApplied::Storage(&error),
                    )
                    .await;
                }
            }
        }
        let result = run_model_attempt(&ctx, &task, attempt_index, metrics.as_deref()).await;
        if journal.is_some() {
            let status = match &result {
                Ok(a) if a.keep => "succeeded",
                Ok(_) => "filtered",
                Err(AiError::HttpTimeout { .. } | AiError::ConnectionFailed(_)) => "unknown",
                Err(error) => error.error_kind(),
            };
            if let Err(error) = ctx
                .ai_result_repo
                .finish_attempt(&claimed, attempt_index as i64, status)
                .await
            {
                return release_not_applied(
                    &emitter,
                    &claimed,
                    "finish_attempt",
                    NotApplied::Storage(&error),
                )
                .await;
            }
        }
        match result {
            Ok(attempt) => {
                return finish_ai_success(
                    &ctx, &emitter, &owner, &claimed, &opts, attempt, model, &chain[0], &attempts,
                )
                .await;
            }
            Err(error) => {
                attempts.push(json!({
                    "attempted_model_id": model,
                    "error_kind": error.error_kind(),
                    "should_fallback": error.should_fallback(),
                }));
                let try_next = error.should_fallback() && attempt_index + 1 < chain.len();
                last_error = Some(error);
                if !try_next {
                    break;
                }
            }
        }
    }

    let error = last_error.expect("model chain is non-empty, so at least one attempt ran");
    finish_ai_failure(
        &ctx,
        &emitter,
        &owner,
        &claimed,
        error,
        opts.max_attempts,
        &attempts,
    )
    .await
}

async fn prepare_live(
    ctx: &AiDeps,
    emitter: &RunEventEmitter<'_>,
    owner: &str,
    claimed: &ClaimedAiResult,
    opts: &AiRunOptions,
) -> Result<Prepared, AiTaskOutcome> {
    let article = match ctx.article_repo.find_by_id(claimed.article_id).await {
        Ok(Some(article)) => article,
        Ok(None) => {
            let message = format!("article {} not found", claimed.article_id);
            return Err(release_permanent_ai_failure(
                ctx,
                emitter,
                owner,
                claimed,
                &message,
                "article_missing",
                (ctx.clock)(),
            )
            .await);
        }
        // A transient read error (pool timeout, busy, serialization failure)
        // says nothing about the task: it goes back through the budgeted
        // retryable release like a 5xx. Only non-retryable errors are final.
        // Either way the run's own database failed (R2-S5): the outcome is
        // flagged so the run reports it, while the release state stays as
        // it landed.
        Err(error) => {
            let message = error.display_user();
            let kind = error.error_kind().to_string();
            let now = (ctx.clock)();
            let mut outcome = if error.is_retryable() {
                release_retryable_ai_failure(
                    ctx,
                    emitter,
                    owner,
                    claimed,
                    &message,
                    &kind,
                    opts.max_attempts,
                    now,
                )
                .await
            } else {
                release_permanent_ai_failure(ctx, emitter, owner, claimed, &message, &kind, now)
                    .await
            };
            outcome.storage_failed = true;
            return Err(outcome);
        }
    };

    // W14-A：模型链 = [主模型(claimed.model_id 行身份), ...fallback]，去重。主模型锚定
    // claimed.model_id（幂等键）而非 opts.model_id —— pending 行可能由旧配置创建，重试须
    // 沿用其身份模型（codex P2 BLOCKER）。一次"模型尝试" = invoke + 写 artifact + parse +
    // outcome 整段；任一步失败且 should_fallback 即试下一个模型（内容类错误在 parse 阶段，
    // 故循环须包住整段而非仅 invoke，codex P3 BLOCKER）。
    let chain = build_model_chain(&claimed.model_id, &opts.fallback_models);
    let mut body_text = article.body_text;
    truncate_chars(&mut body_text, opts.max_input_chars as usize);
    let task = AiTask {
        article_ai_result_id: claimed.id,
        article_id: claimed.article_id,
        title: article.title,
        body_text,
        category_key: opts.category_key.clone(),
        prompt_template: opts.prompt_template.clone(),
        model_id: String::new(),
        max_tokens: opts.max_tokens,
        temperature: opts.temperature,
        reasoning_effort: opts.reasoning_effort,
    };

    Ok(Prepared {
        task,
        models: chain,
        journal: None,
    })
}

/// W14-A：构造模型尝试链 `[主模型, ...fallback]`，主模型恒在首位，其余 trim / 去空白 /
/// 去主模型 / 链内去重。effective 层已规范化 fallback，但主模型此处取 `claimed.model_id`
/// （行身份，可能与当前配置主模型不同），故仍在此去重一次。
pub(super) fn build_model_chain(primary: &str, fallback_models: &[String]) -> Vec<String> {
    let mut chain = vec![primary.to_string()];
    for model in fallback_models {
        let model = model.trim();
        if !model.is_empty() && !chain.iter().any(|existing| existing == model) {
            chain.push(model.to_string());
        }
    }
    chain
}

/// 一次模型尝试的成功产物。
pub(super) struct SuccessfulAttempt {
    pub(super) outcome: AiSuccessOutcome,
    pub(super) keep: bool,
    pub(super) raw_artifact_id: Option<i64>,
}

/// 单个模型的一次完整尝试：invoke + 写 raw artifact + parse + 构造 outcome。
/// 任一步失败返回 `AiError`，由 [`process_one`] 按 `should_fallback` 决定换模型 / 终止。
async fn run_model_attempt(
    ctx: &AiDeps,
    task: &AiTask,
    attempt_index: usize,
    metrics: Option<&dyn rss_ai_news_observability::MetricsRecorder>,
) -> Result<SuccessfulAttempt, AiError> {
    let started = metrics.map(|_| std::time::Instant::now());
    let response = ctx.ai_client.invoke(task).await;
    if let (Some(metrics), Some(started)) = (metrics, started) {
        let model = task.model_id.as_str();
        let status = if response.is_ok() { "ok" } else { "error" };
        metrics.histogram_observe(
            "rss_ai_call_duration_seconds",
            &[("model", model)],
            started.elapsed().as_secs_f64(),
        );
        metrics.counter_inc(
            "rss_ai_call_total",
            &[("model", model), ("status", status)],
            1,
        );
    }
    let response = response?;
    let raw_artifact_id =
        write_ai_raw_response_artifact(ctx, task.article_ai_result_id, attempt_index, &response)
            .await;
    let parsed = parse_response(task.article_ai_result_id, &response.raw_response)?;
    let keep = matches!(parsed, ParsedResponse::Output(_));
    let outcome = success_outcome_from_response(parsed, raw_artifact_id, &response)?;
    Ok(SuccessfulAttempt {
        outcome,
        keep,
        raw_artifact_id,
    })
}

async fn write_ai_raw_response_artifact(
    ctx: &AiDeps,
    ai_result_id: i64,
    attempt_index: usize,
    response: &AiResponse,
) -> Option<i64> {
    // W14-A：attempt 0 用 `ai_result_id` 作 key（无 fallback 时与历史一致、replay 兼容）；
    // fallback 尝试用 `{id}#a{idx}` 各自留一份，避免 upsert 互相覆盖（codex P3 MEDIUM）。
    // 获胜尝试的 artifact id 经 article_ai_results.raw_response_artifact_id 始终可达。
    let artifact_key = if attempt_index == 0 {
        ai_result_id.to_string()
    } else {
        format!("{ai_result_id}#a{attempt_index}")
    };
    let artifact_writer = ArtifactWriter {
        config: &ctx.artifact,
        repo: ctx.artifact_repo.as_ref(),
    };
    match artifact_writer
        .write_inline(
            "ai_raw_response",
            &artifact_key,
            response.raw_response.as_bytes(),
        )
        .await
    {
        Ok(id) => Some(id),
        Err(error) => {
            tracing::warn!(
                ai_result_id,
                "failed to persist AI raw response artifact before release: {error}"
            );
            None
        }
    }
}

fn success_outcome_from_response(
    parsed: ParsedResponse,
    raw_artifact_id: Option<i64>,
    response: &AiResponse,
) -> Result<AiSuccessOutcome, AiError> {
    let usage = response.usage.as_ref();
    let (summary, tags_json, importance_score, keep_decision) = match parsed {
        ParsedResponse::Output(output) => {
            let tags_json = serde_json::to_string(&output.tags)
                .map_err(|err| AiError::InvalidJson(err.to_string()))?;
            (
                output.summary,
                tags_json,
                Some(i32::from(output.importance_score.get())),
                Some(output.keep_decision),
            )
        }
        ParsedResponse::Filtered(filtered) => {
            (filtered.reason, "[]".to_string(), None, Some(false))
        }
    };

    Ok(AiSuccessOutcome {
        summary,
        tags_json,
        importance_score,
        keep_decision,
        raw_response_artifact_id: raw_artifact_id,
        tokens_in: usage.map(|usage| clamp_u64_to_i64(usage.tokens_in)),
        tokens_out: usage.map(|usage| clamp_u64_to_i64(usage.tokens_out)),
        cost_micro_usd: usage.and_then(|usage| usage.cost_micro_usd),
        latency_ms: Some(clamp_u64_to_i64(response.latency_ms)),
    })
}

pub(super) fn truncate_chars(value: &mut String, max_chars: usize) {
    if let Some((end, _)) = value.char_indices().nth(max_chars) {
        value.truncate(end);
    }
}

fn clamp_u64_to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_body_truncation_preserves_utf8_and_bounds() {
        for (max, expected) in [
            (0, ""),
            (1, "中"),
            (2, "中文"),
            (3, "中文A"),
            (100, "中文A"),
        ] {
            let mut body = "中文A".to_string();
            truncate_chars(&mut body, max);
            assert_eq!(body, expected);
        }
    }

    #[test]
    fn model_chain_puts_primary_first_and_dedups() {
        // 主模型恒首位；trim / 去空白 / 去主模型 / 链内去重。
        let chain = build_model_chain(
            "gpt-primary",
            &[
                "  gpt-primary  ".to_string(), // == 主模型 → 去除
                "deepseek".to_string(),
                " deepseek ".to_string(), // 链内重复 → 去除
                String::new(),            // 空白 → 去除
                "claude".to_string(),
            ],
        );
        assert_eq!(chain, ["gpt-primary", "deepseek", "claude"]);
    }

    #[test]
    fn model_chain_without_fallback_is_just_primary() {
        assert_eq!(build_model_chain("only", &[]), ["only"]);
    }
}
