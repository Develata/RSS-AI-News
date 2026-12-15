//! Historical experiments share a version definition. Each article additionally
//! binds that definition to the original text and the rendered request digests.
use rss_ai_news_ai::{
    AiTask,
    client::{SYSTEM_MESSAGE, chat_completions_url, request_body},
};
use rss_ai_news_domain::dto::ai::ReasoningEffort;
use rss_ai_news_storage::{
    BackfillArticleCandidate, ClaimedAiResult, StorageError,
    repo::ai_input::{HashedInput, StoredInput},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;

use super::{AiRunOptions, ai_lease_budget_seconds, process::build_model_chain};
use crate::{AiDeps, BackfillAiOptions, RuntimeError};

// The HTTP timeout excludes queueing and durable receipt handling.
pub(super) const RECEIPT_ALLOWANCE: std::time::Duration = std::time::Duration::from_millis(500);

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct BackfillInputOptions {
    pub template: String,
    pub fallback_models: Vec<String>,
    pub max_input_chars: u32,
    pub max_tokens: u32,
    pub temperature: f32,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub endpoint_sha256: Option<String>,
}

fn digest(bytes: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(bytes))
}

impl BackfillInputOptions {
    pub fn template_sha256(&self) -> String {
        digest(&self.template)
    }
    pub fn endpoint_digest(base: &str) -> Result<String, RuntimeError> {
        let url = chat_completions_url(base)?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(RuntimeError::Config(
                "请为 AI 回填指定有效的 HTTP(S) 模型服务地址".into(),
            ));
        }
        Ok(digest(url.as_str()))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Definition {
    renderer: u32,
    system: String,
    category: String,
    schema: i64,
    model: String,
    input: BackfillInputOptions,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArticleInput {
    article_id: i64,
    prompt_version: i64,
    definition_sha256: String,
    title: String,
    body_text: String,
    requests: Vec<String>,
}

fn encode(value: &impl Serialize) -> Result<HashedInput, RuntimeError> {
    let json = serde_json::to_string(value)
        .map_err(|_| RuntimeError::Config("无法保存回填输入".into()))?;
    Ok(HashedInput {
        sha256: digest(&json),
        json,
    })
}

pub(super) struct Prepared {
    pub task: AiTask,
    pub models: Vec<String>,
    pub journal: Option<Box<Journal>>,
}

pub(super) struct Journal {
    pub proof: StoredInput,
    pub requests: Vec<String>,
}

impl Definition {
    pub(crate) fn new(opts: &BackfillAiOptions) -> Result<(Self, HashedInput), RuntimeError> {
        let mut input = opts.input.clone();
        input.fallback_models = build_model_chain(&opts.model_id, &input.fallback_models)
            .into_iter()
            .skip(1)
            .collect();
        let def = Self {
            renderer: 1,
            system: SYSTEM_MESSAGE.into(),
            category: opts.category_key.clone(),
            schema: opts.output_schema_version,
            model: opts.model_id.clone(),
            input,
        };
        let serialized = encode(&def)?;
        Ok((def, serialized))
    }

    fn task(&self, id: i64, article_id: i64, title: String, body_text: String) -> AiTask {
        AiTask {
            article_ai_result_id: id,
            article_id,
            title,
            body_text,
            category_key: self.category.clone(),
            prompt_template: Arc::from(self.input.template.as_str()),
            model_id: self.model.clone(),
            max_tokens: self.input.max_tokens,
            temperature: self.input.temperature,
            reasoning_effort: self.input.reasoning_effort,
        }
    }

    fn models(&self) -> Vec<String> {
        build_model_chain(&self.model, &self.input.fallback_models)
    }

    pub(crate) fn freeze(
        &self,
        row: BackfillArticleCandidate,
        prompt_version: i64,
        definition_sha256: &str,
    ) -> Result<HashedInput, RuntimeError> {
        let mut task = self.task(0, row.article_id, row.title, row.body_text);
        super::process::truncate_chars(&mut task.body_text, self.input.max_input_chars as usize);
        let requests = request_digests(&mut task, &self.models());
        encode(&ArticleInput {
            article_id: row.article_id,
            prompt_version,
            definition_sha256: definition_sha256.into(),
            title: task.title,
            body_text: task.body_text,
            requests,
        })
    }
}

fn request_digests(task: &mut AiTask, models: &[String]) -> Vec<String> {
    models
        .iter()
        .map(|model| {
            task.model_id.clone_from(model);
            digest(serde_json::to_vec(&request_body(task)).expect("JSON request value"))
        })
        .collect()
}

pub(super) enum Resolution {
    Live,
    Pinned(Prepared),
    Blocked(&'static str),
}

pub(super) async fn resolve(
    ctx: &AiDeps,
    claimed: &ClaimedAiResult,
    opts: &AiRunOptions,
) -> Result<Resolution, StorageError> {
    if claimed.input_origin == "live" {
        return Ok(Resolution::Live);
    }
    let stored = ctx.ai_result_repo.stored_input(claimed.id).await?;
    Ok(classify(ctx, claimed, opts, stored))
}

pub(super) fn classify(
    ctx: &AiDeps,
    claimed: &ClaimedAiResult,
    opts: &AiRunOptions,
    stored: StoredInput,
) -> Resolution {
    if claimed.input_origin == "live"
        && stored.input_json.is_none()
        && stored.input_sha256.is_none()
        && stored.definition_json.is_none()
        && !stored.has_attempts
    {
        return Resolution::Live;
    }
    if claimed.input_origin == "legacy" {
        if stored.is_builtin_live() {
            return Resolution::Live;
        }
        return Resolution::Blocked("旧任务缺少可验证的原始提示词及请求参数");
    }
    match verify(ctx, claimed, opts, stored) {
        Ok(input) => Resolution::Pinned(input),
        Err(reason) => Resolution::Blocked(reason),
    }
}

fn verify(
    ctx: &AiDeps,
    claimed: &ClaimedAiResult,
    opts: &AiRunOptions,
    stored: StoredInput,
) -> Result<Prepared, &'static str> {
    const MISSING: &str = "缺少原始回填输入或摘要";
    const INVALID: &str = "回填输入、模板或任务身份校验失败";
    let definition = stored.definition_json.as_deref().ok_or(MISSING)?;
    let sha = stored.definition_sha256.as_deref().ok_or(MISSING)?;
    let json = stored.input_json.as_deref().ok_or(MISSING)?;
    if digest(definition) != sha || digest(json) != stored.input_sha256.as_deref().ok_or(MISSING)? {
        return Err(INVALID);
    }
    let def: Definition = serde_json::from_str(definition).map_err(|_| INVALID)?;
    let input: ArticleInput = serde_json::from_str(json).map_err(|_| INVALID)?;
    if claimed.input_origin != "pinned"
        || stored.kind != "prompt"
        || def.renderer != 1
        || def.system != SYSTEM_MESSAGE
        || def.category != opts.category_key
        || def.model != claimed.model_id
        || def.schema != claimed.output_schema_version
        || def.input.template_sha256() != stored.payload_sha256
        || input.article_id != claimed.article_id
        || input.prompt_version != claimed.prompt_version
        || input.definition_sha256 != sha
    {
        return Err(INVALID);
    }
    if def.input.endpoint_sha256 != ctx.ai_client.endpoint().map(digest) {
        return Err("模型服务地址与回填时不符，请恢复原地址");
    }
    let models = def.models();
    if let Some(timeout) = ctx.ai_client.timeout()
        && std::time::Duration::from_secs(ai_lease_budget_seconds(
            opts.process_batch_size,
            ctx.http.concurrent_fetches,
            timeout.as_secs(),
            models.len() - 1,
        ))
        .saturating_add(RECEIPT_ALLOWANCE)
            > std::time::Duration::from_secs(ctx.lease.ai_duration_seconds)
    {
        return Err("原模型链所需租约过长，请减小 --batch-size 或增加 lease.ai_duration_seconds");
    }
    let mut task = def.task(claimed.id, claimed.article_id, input.title, input.body_text);
    if request_digests(&mut task, &models) != input.requests {
        return Err("请求正文与原始摘要不符");
    }
    Ok(Prepared {
        task,
        models,
        journal: Some(Box::new(Journal {
            proof: stored,
            requests: input.requests,
        })),
    })
}
