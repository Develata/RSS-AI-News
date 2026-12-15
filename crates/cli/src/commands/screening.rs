use super::decision_run::{config_error, issues_error, settings};
use crate::{context_factory::build_decision_run_deps, error::CliError};
use rss_ai_news_config::{CategoryConfig, LoadedConfig, validate::ConfigWarning};
use rss_ai_news_decision::{
    DecisionSettings, Provider, SystemOneClient, canonical_policy, execution_key, policy_version,
    provider::validate_questions,
    questions_from_section,
    screening::{Action, Mode, Screening, Workflow},
};
use rss_ai_news_runtime::{CategoryPlan, flows::screening::ScreeningPlan};
use rss_ai_news_storage::{
    DecisionExecution, DecisionIdentity, StoragePool, repo::screening::ScreeningRepo,
};
use std::sync::Arc;

pub(super) struct Prepared {
    policy: Screening,
    category: CategoryPlan,
    settings: DecisionSettings,
    model: String,
    client: Option<SystemOneClient>,
}
impl Prepared {
    pub fn warning(&self) -> Option<ConfigWarning> {
        if self.policy.mode != Mode::Enforce {
            return None;
        }
        let (code, message) = match &self.policy.approval {
            None => (
                "screening_enforce_unapproved",
                "Enforcing Jev without an approval binding",
            ),
            Some(a) if a.policy_version != self.category.identity.policy_version => (
                "screening_policy_mismatch",
                "Jev policy differs from approval. Screening will only observe",
            ),
            _ => return None,
        };
        Some(ConfigWarning {
            code,
            field: "category.screening",
            message,
            category: Some(self.category.identity.category_key.clone()),
        })
    }
    pub fn build(self, pool: &StoragePool) -> ScreeningPlan {
        if let Some(w) = self.warning() {
            tracing::warn!(code=w.code,category=?w.category,"{}",w.message);
        }
        let client = self.client.map(|client| {
            build_decision_run_deps(
                pool,
                Arc::new(client),
                &self.settings,
                DecisionExecution {
                    provider: "jev".into(),
                    requested_model: self.model,
                    laya_max_len: None,
                },
            )
        });
        ScreeningPlan {
            max_state_chars: self.settings.max_state_chars,
            policy: self.policy,
            category: Arc::new(self.category),
            repo: ScreeningRepo(pool.clone()),
            client,
        }
    }
}

pub(super) fn online(
    loaded: &LoadedConfig,
    c: &CategoryConfig,
) -> Result<Option<Prepared>, CliError> {
    let Some(mut prepared) = prepare(loaded, c)? else {
        return Ok(None);
    };
    let policy = &prepared.policy;
    if policy.jev_max_requests != Some(0) && policy.routes.iter().any(|r| r.action != Action::Llm) {
        prepared.client = match prepared
            .settings
            .build_client(|n| loaded.env.resolve_secret(n))
        {
            Ok(Some(client)) => Some(client),
            _ if policy.mode == Mode::Enforce => {
                return Err(config_error(
                    &c.category.key,
                    "category.screening",
                    "online enforcement requires a usable Jev client; check decision settings and credentials",
                ));
            }
            _ => {
                tracing::warn!("Jev client unavailable; screening will only observe");
                None
            }
        };
    }
    Ok(Some(prepared))
}

/// Publication reads the online policy and evidence, without constructing
/// a provider client or imposing credential checks on a local publish.
pub(super) fn for_publish(
    loaded: &LoadedConfig,
    category: &CategoryConfig,
    pool: &StoragePool,
) -> Result<Option<ScreeningPlan>, CliError> {
    Ok(prepare(loaded, category)?.map(|p| p.build(pool)))
}

/// Historical enqueue never initiates network traffic.
pub(super) fn offline(
    loaded: &LoadedConfig,
    c: &CategoryConfig,
) -> Result<Option<Prepared>, CliError> {
    Ok(prepare(loaded, c)?.map(|mut prepared| {
        prepared.policy.jev_max_requests = Some(0);
        prepared
    }))
}

pub(super) fn prepare(
    loaded: &LoadedConfig,
    c: &CategoryConfig,
) -> Result<Option<Prepared>, CliError> {
    let key = &c.category.key;
    let Some(section) = loaded
        .decision
        .screening
        .iter()
        .find(|v| &v.category_key == key)
    else {
        return Ok(None);
    };
    let fail = |m: &str| config_error(&section.source, "category.screening", m);
    let sources = c.sources.iter().map(|s| s.key.as_str()).collect::<Vec<_>>();
    let policy = Screening::parse(&section.value, &sources).map_err(fail)?;
    if policy.workflow == Workflow::Llm {
        return Ok(None);
    }
    let settings = settings(loaded)?;
    if settings.provider != Provider::Jev {
        return Err(fail("screening requires the Jev provider"));
    }
    let model = settings
        .model
        .clone()
        .ok_or_else(|| fail("Jev model required"))?;
    let input = loaded
        .decision
        .categories
        .iter()
        .find(|v| &v.category_key == key)
        .ok_or_else(|| fail("category.decision.questions required"))?;
    let questions = questions_from_section(&input.value)
        .map_err(|issues| issues_error(&section.source, issues))?;
    let issues = validate_questions(Provider::Jev, &questions, "category.decision.questions");
    if !issues.is_empty() {
        return Err(issues_error(&section.source, issues));
    }
    policy.validate_questions(&questions).map_err(fail)?;
    let category = CategoryPlan {
        identity: DecisionIdentity {
            category_key: key.clone(),
            execution_key: execution_key(Provider::Jev, &model, settings.laya_max_len),
            policy_version: policy_version(&questions, settings.max_state_chars),
        },
        canonical_policy_json: canonical_policy(&questions, settings.max_state_chars),
        questions,
    };
    Ok(Some(Prepared {
        policy,
        category,
        settings,
        model,
        client: None,
    }))
}
