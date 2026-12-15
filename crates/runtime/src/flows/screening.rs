//! One screening budget per category and invocation. Prepare a bounded page
//! outside the transaction. Score ties preserve the original candidate order.
use super::decision_run::{CategoryPlan, DecisionRunDeps, screen_one};
use rss_ai_news_decision::screening::{self, Action, Mode, Screening, Unsure, Workflow};
use rss_ai_news_storage::{
    DecisionResultRepo, DecisionResultRepository, StorageError, build_owner_id,
    repo::screening::{Evidence, ScreeningRepo, Verdict},
};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};
use time::OffsetDateTime;

pub struct ScreeningPlan {
    pub max_state_chars: u32,
    pub policy: Screening,
    pub category: Arc<CategoryPlan>,
    pub repo: ScreeningRepo,
    pub client: Option<Arc<DecisionRunDeps>>,
}

pub(super) struct Pass<'a> {
    pub plan: &'a ScreeningPlan,
    offline: bool,
    left: u32,
    deadline: Instant,
    stopped: Option<&'static str>,
    fingerprint: String,
}
impl ScreeningPlan {
    fn requires_prefetch(&self) -> bool {
        self.policy.mode == Mode::Enforce
            && self.policy.jev_max_requests == Some(0)
            && self.policy.on_unsure == Unsure::Block
    }

    pub(super) async fn holds_report(
        &self,
        category: &str,
        since: OffsetDateTime,
        until: OffsetDateTime,
    ) -> Result<bool, StorageError> {
        let key = &self.category.identity;
        if key.category_key != category {
            return Err(StorageError::Conflict {
                table: "feed_sources".into(),
                key: category.to_owned(),
            });
        }
        let sources = self
            .policy
            .routes
            .iter()
            .filter(|route| route.action != Action::Llm)
            .flat_map(|route| route.sources.iter().map(String::as_str))
            .collect::<Vec<_>>();
        // Without a matching decision row, wait only where ai-run would
        // also wait. Unknown or unapproved models degrade to observation.
        let require = self.requires_prefetch() && self.policy.approved(&key.policy_version, None);
        self.repo
            .awaiting_publication(key, &sources, since, until, require)
            .await
    }

    pub(super) fn ranks_candidates(&self) -> bool {
        self.policy.routes.iter().any(|r| r.action == Action::TopK)
    }

    pub(super) fn offline(&self) -> Pass<'_> {
        Pass {
            offline: true,
            left: 0,
            ..self.start(0)
        }
    }

    pub(super) fn start(&self, batch: u32) -> Pass<'_> {
        let key = &self.category.identity;
        Pass {
            plan: self,
            offline: false,
            left: self.policy.jev_max_requests.unwrap_or(batch),
            deadline: Instant::now()
                + Duration::from_secs(self.policy.jev_budget_seconds.unwrap_or(60).into()),
            stopped: None,
            fingerprint: self
                .policy
                .fingerprint(&key.policy_version, &key.execution_key),
        }
    }
}
impl Pass<'_> {
    async fn fetch(
        &mut self,
        id: i64,
        recover: bool,
    ) -> Result<Option<&'static str>, StorageError> {
        if let Some(reason) = self.stopped {
            return Ok(Some(reason));
        }
        if self.left == 0 || Instant::now() >= self.deadline {
            return Ok(Some("budget"));
        }
        let Some(deps) = &self.plan.client else {
            return Ok(Some("missing"));
        };
        let plan = &self.plan.category;
        let owner: Arc<str> = build_owner_id().into();
        let now = Instant::now();
        let deadline = self
            .deadline
            .min(now + Duration::from_secs(deps.settings.lease_seconds.into()));
        let repo = &self.plan.repo;
        let result = tokio::time::timeout_at(deadline.into(), async {
            if recover {
                // Same identity, cutoff and retry accounting as decision-run.
                // Only online screening may reclaim an abandoned shadow request.
                let now = OffsetDateTime::now_utc();
                deps.decision_repo
                    .reclaim_expired(&plan.identity, now)
                    .await?;
                deps.decision_repo
                    .terminalize_exhausted(&plan.identity, deps.settings.max_attempts, now)
                    .await?;
            }
            deps.decision_repo
                .upsert_policy(
                    &plan.identity.policy_version,
                    &plan.canonical_policy_json,
                    OffsetDateTime::now_utc(),
                )
                .await?;
            let Some(row) = repo
                .claim(
                    id,
                    &plan.identity,
                    &deps.execution.requested_model,
                    &owner,
                    deps.settings.lease_seconds,
                    deps.settings.max_attempts,
                )
                .await?
            else {
                return Ok::<_, StorageError>(None);
            };
            self.left -= 1;
            Ok(Some(
                screen_one(deps.clone(), plan.clone(), row, owner, deadline).await,
            ))
        })
        .await;
        match result {
            Err(_) => self.stopped = Some("budget"),
            Ok(Err(e)) => return Err(e),
            Ok(Ok(Some(r))) if r.rate_limited => self.stopped = Some("rate_limited"),
            Ok(Ok(Some(r))) if r.abort.is_some() || r.pause => self.stopped = Some("failed"),
            _ => {}
        }
        Ok(self.stopped)
    }

    /// None leaves the article eligible for a later pass, without a first verdict.
    async fn assess(&mut self, id: i64, mut ev: Evidence) -> Result<Option<Verdict>, StorageError> {
        let plan = self.plan;
        let key = &plan.category.identity;
        let config = &plan.policy;
        let route = config
            .routes
            .iter()
            .find(|r| r.sources.contains(&ev.source_key));
        let action = route.map_or(Action::Llm, |r| r.action);
        let mut reason = "missing";
        let mut scores = None;
        if action == Action::Llm {
            ev.id = None;
            ev.answers_json = None;
            ev.reported_model = None;
        } else {
            let expired = ev.expired(OffsetDateTime::now_utc());
            if expired || ev.state.as_deref().is_none_or(|s| s == "pending") {
                if let Some(cause) = self.fetch(id, expired).await? {
                    reason = cause;
                }
                if let Some(new) = plan.repo.evidence(id, key).await? {
                    // Do not apply a route chosen before the HTTP call to a new source.
                    if new.source_key != ev.source_key {
                        return Err(StorageError::Conflict {
                            table: "feed_sources".into(),
                            key: id.to_string(),
                        });
                    }
                    ev = new;
                }
            }
            if ev.running() {
                // Missing model metadata while a request is outstanding is
                // not proof of drift. Only a known policy mismatch already
                // makes an enforce route observational without the answer.
                let observe = config.mode == Mode::Observe
                    || config
                        .approval
                        .as_ref()
                        .is_some_and(|a| a.policy_version != key.policy_version);
                if self.offline
                    || !observe
                    || !expired
                    || !ev.expired(OffsetDateTime::now_utc())
                    || ev.category_key.as_deref() != Some(key.category_key.as_str())
                {
                    return Ok(None);
                }
            }
            if ev.id.is_some()
                && (ev.provider.as_deref() != Some("jev")
                    || ev.category_key.as_deref() != Some(&key.category_key)
                    || ev
                        .requested_model
                        .as_ref()
                        .is_none_or(|m| format!("jev:{m}") != key.execution_key))
            {
                reason = "identity_mismatch";
            } else if ev.state.as_deref() == Some("succeeded") {
                // A valid answer for another revision cannot rank this article.
                // Reuse decision-run's bounded reader, including SQLite NUL handling.
                if let Some(expected) = ev.state_sha256.as_deref() {
                    let article = DecisionResultRepo::new_with_storage(plan.repo.0.clone())
                        .load_article(id, plan.max_state_chars)
                        .await?;
                    if article.is_some_and(|a| {
                        screening::input_sha256(&a.title, &a.body_text) == expected
                    }) {
                        scores = screening::scores(
                            &plan.category.questions,
                            ev.requested_model.as_deref().unwrap_or_default(),
                            ev.reported_model.as_deref().unwrap_or_default(),
                            ev.answers_json.as_deref().unwrap_or_default(),
                        );
                        reason = "malformed";
                    } else {
                        reason = "input_mismatch";
                    }
                } else {
                    reason = "missing_input";
                }
            } else if ev.state.as_deref() == Some("failed")
                || (!ev.running() && reason == "missing" && ev.last_error_kind.is_some())
            {
                reason = "failed";
            }
        }
        let unsure = config.on_unsure == Unsure::Dispatch;
        let (pass, mut why) = match (action, scores, route) {
            (Action::Llm, _, _) => (true, "route_llm"),
            (Action::Gate, Some(s), Some(r)) => match s.gate(r) {
                Some(true) => (true, "valuable"),
                Some(false) => (false, "rejectable"),
                None => (unsure, "uncertain"),
            },
            (Action::TopK, Some(_), _) => (true, "in_quota"),
            _ => (unsure, reason),
        };
        let evidence_reason = if action == Action::TopK && scores.is_some() {
            "scored"
        } else {
            why
        };
        let mut enforce = config.mode == Mode::Enforce;
        let approval_status = if action == Action::Llm || config.approval.is_none() {
            "not_required"
        } else if config.approved(&key.policy_version, ev.reported_model.as_deref()) {
            "approved"
        } else {
            enforce = false;
            why = if config
                .approval
                .as_ref()
                .is_some_and(|a| a.policy_version != key.policy_version)
            {
                "not_approved_policy"
            } else if ev.reported_model.is_none() {
                "model_unknown"
            } else {
                "model_not_approved"
            };
            tracing::warn!(
                article_id = id,
                reason = why,
                "screening approval unavailable or mismatched; observing"
            );
            why
        };
        // An explicit online zero delegates evidence collection to decision-run.
        // It may have run before intake, or returned a retryable row to pending.
        // Don't turn that ordering into a permanent rejection. An exhausted
        // positive allowance, offline backfill and terminal evidence retain
        // their existing policy. Observe and dispatch can already proceed.
        if !self.offline
            && plan.requires_prefetch()
            && enforce
            && evidence_reason == "budget"
            && matches!(ev.state.as_deref(), None | Some("pending"))
        {
            return Ok(None);
        }
        Ok(Some(Verdict {
            answers_sha256: ev
                .answers_json
                .as_ref()
                .map(|a| hex::encode(Sha256::digest(a.as_bytes()))),
            evidence: ev,
            pass,
            reason: why,
            evidence_reason,
            approval_status,
            mode: if enforce { "enforce" } else { "observe" },
            route: route.map_or_else(|| "".into(), |r| r.name.clone()),
            action: match action {
                Action::Gate => "gate",
                Action::TopK => "top_k",
                Action::Llm => "llm",
            },
            workflow: if config.workflow == Workflow::JevGate {
                "jev_gate"
            } else {
                "jev_routed"
            },
            score: scores.map(|s| s.rank()),
            keep: scores.map(|s| s.keep),
            importance: scores.map(|s| s.importance),
            quota: route.and_then(|r| r.k.map(|k| (k, r.period_hours.unwrap_or(24)))),
            fingerprint: self.fingerprint.clone(),
        }))
    }

    /// Only reorder a fully consumed prefix. The caller keeps its original
    /// keyset cursor, so neither the fresh nor the backlog side can lose rows.
    pub async fn prepare<T>(
        &mut self,
        rows: &mut Vec<T>,
        id: impl Fn(&T) -> i64,
    ) -> Result<(HashMap<i64, Verdict>, u32), StorageError> {
        let mut verdicts = HashMap::new();
        let mut deferred = HashSet::new();
        for row in rows.iter() {
            let article = id(row);
            if let Some(ev) = self
                .plan
                .repo
                .evidence(article, &self.plan.category.identity)
                .await?
            {
                match self.assess(article, ev).await? {
                    Some(v) => {
                        verdicts.insert(article, v);
                    }
                    None => {
                        deferred.insert(article);
                    }
                }
            }
        }
        // Both online and offline callers otherwise insert an ordinary task
        // when there is no verdict. Their keyset cursors already cover this page.
        rows.retain(|row| !deferred.contains(&id(row)));
        let rank = |row: &T| {
            verdicts
                .get(&id(row))
                .filter(|v| v.quota.is_some())
                .and_then(|v| v.score)
                .unwrap_or(-1.)
        };
        rows.sort_by(|a, b| rank(b).total_cmp(&rank(a)));
        Ok((verdicts, deferred.len() as u32))
    }
}
