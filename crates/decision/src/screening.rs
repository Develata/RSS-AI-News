//! Optional per-source screening. Accept only the normalized document the
//! existing Jev decoder would produce for the current questions and model.
use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    Provider, QuestionKind, QuestionSpec, answers_document, provider, response::WireResponse,
};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Workflow {
    #[default]
    Llm,
    JevGate,
    JevRouted,
}
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Observe,
    Enforce,
}
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Unsure {
    #[default]
    Block,
    Dispatch,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Llm,
    Gate,
    TopK,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub name: String,
    pub sources: Vec<String>,
    pub action: Action,
    pub max_keep_probability: Option<f64>,
    pub max_upper_mass: Option<f64>,
    pub k: Option<u32>,
    pub period_hours: Option<u32>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    pub policy_version: String,
    pub approved_models: Option<Vec<String>>,
}
#[derive(Clone, Debug, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Screening {
    pub workflow: Workflow,
    pub mode: Mode,
    pub on_unsure: Unsure,
    pub routes: Vec<Route>,
    pub approval: Option<Approval>,
    pub jev_max_requests: Option<u32>,
    pub jev_budget_seconds: Option<u32>,
}

impl Screening {
    pub fn parse(value: &toml::Value, sources: &[&str]) -> Result<Self, &'static str> {
        let s: Self = value
            .clone()
            .try_into()
            .map_err(|_| "unknown or malformed screening field")?;
        if s.workflow == Workflow::Llm {
            return Ok(s);
        }
        if s.routes.is_empty() || !(1..=300).contains(&s.jev_budget_seconds.unwrap_or(60)) {
            return Err("provide routes and a time budget between 1 and 300 seconds");
        }
        if let Some(a) = &s.approval
            && (a.policy_version.len() != 64
                || !a.policy_version.bytes().all(|c| c.is_ascii_hexdigit())
                || a.approved_models
                    .as_ref()
                    .is_some_and(|m| m.is_empty() || m.iter().any(|v| v.trim().is_empty())))
        {
            return Err("invalid policy_version or approved_models");
        }
        let mut seen = HashSet::new();
        let mut names = HashSet::new();
        for r in &s.routes {
            if r.name.trim().is_empty()
                || !names.insert(&r.name)
                || r.sources.is_empty()
                || r.sources
                    .iter()
                    .any(|k| !sources.contains(&k.as_str()) || !seen.insert(k))
            {
                return Err("route names and configured source keys must be nonempty and unique");
            }
            let gate = r.max_keep_probability.is_some() || r.max_upper_mass.is_some();
            let quota = r.k.is_some() || r.period_hours.is_some();
            let valid = match r.action {
                Action::Llm => !gate && !quota,
                Action::Gate => {
                    !quota
                        && (0.0..=0.5).contains(&r.max_keep_probability.unwrap_or(0.3))
                        && (0.0..=1.0).contains(&r.max_upper_mass.unwrap_or(0.5))
                }
                Action::TopK => {
                    !gate
                        && s.workflow == Workflow::JevRouted
                        && r.k.is_some_and(|v| v > 0)
                        && (1..=8760).contains(&r.period_hours.unwrap_or(24))
                }
            };
            if !valid {
                return Err("invalid screening workflow, threshold or quota");
            }
        }
        Ok(s)
    }

    pub fn validate_questions(&self, questions: &[QuestionSpec]) -> Result<(), &'static str> {
        if questions
            .iter()
            .any(|q| q.id == "q_keep" && matches!(q.kind, QuestionKind::Noul { .. }))
            && questions.iter().any(|q| {
                q.id == "q_importance"
                    && matches!(&q.kind,QuestionKind::Score{levels} if levels.len()==5)
            })
        {
            Ok(())
        } else {
            Err("Jev screening requires q_keep (noul) and q_importance (five score levels)")
        }
    }

    pub fn fingerprint(&self, policy: &str, execution: &str) -> String {
        hex::encode(Sha256::digest(
            json!(["screening-v1", self, policy, execution]).to_string(),
        ))
    }

    pub fn approved(&self, policy: &str, model: Option<&str>) -> bool {
        self.approval.as_ref().is_none_or(|a| {
            a.policy_version == policy
                && a.approved_models
                    .as_ref()
                    .is_none_or(|m| model.is_some_and(|v| m.iter().any(|x| x == v)))
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Scores {
    pub keep: f64,
    pub importance: f64,
    pub upper: f64,
}
impl Scores {
    pub fn rank(self) -> f64 {
        self.keep * self.importance
    }
    pub fn gate(self, route: &Route) -> Option<bool> {
        let threshold = route.max_keep_probability.unwrap_or(0.3);
        let upper = route.max_upper_mass.unwrap_or(0.5);
        if self.keep < threshold && self.upper <= upper {
            Some(false)
        } else if self.keep >= 1.0 - threshold || self.upper > upper {
            Some(true)
        } else {
            None
        }
    }
}

/// Hash the same title and bounded body the Jev client would send.
pub fn input_sha256(title: &str, body_prefix: &str) -> String {
    crate::client::state_sha256(&provider::state_value(title, body_prefix))
}

pub fn scores(
    questions: &[QuestionSpec],
    requested: &str,
    reported: &str,
    document: &str,
) -> Option<Scores> {
    let doc: Value = serde_json::from_str(document).ok()?;
    let rows = doc.get("answers")?.as_array()?;
    if rows.len() != questions.len() {
        return None;
    }
    let mut answers = serde_json::Map::new();
    for (q, row) in questions.iter().zip(rows) {
        let wire = match &q.kind {
            QuestionKind::Noul { .. } => json!({"type":"noul","noul":row["p_yes"]}),
            QuestionKind::Choice { .. } => {
                json!({"type":"choice","choice":row["label"],"probabilities":row["probabilities"],"confidence":row["spread_confidence"]["value"]})
            }
            QuestionKind::Score { .. } => {
                let ps: serde_json::Map<String, Value> = row["probabilities"]
                    .as_array()?
                    .iter()
                    .enumerate()
                    .map(|(i, p)| (i.to_string(), p.clone()))
                    .collect();
                json!({"type":"score","score":row["expected"],"probabilities":ps,"confidence":row["spread_confidence"]["value"]})
            }
        };
        answers.insert(q.id.clone(), wire);
    }
    let wire: WireResponse = serde_json::from_value(
        json!({"model":reported,"answers":answers,"usage":{"input_tokens":0}}),
    )
    .ok()?;
    let decoded = provider::decode(
        Provider::Jev,
        &provider::WireParams {
            model: requested,
            laya_max_len: 0,
        },
        questions,
        wire,
    )
    .ok()?;
    if answers_document(questions, &decoded.answers)? != doc {
        return None;
    }
    let keep = rows.iter().find(|r| r["id"] == "q_keep")?["p_yes"].as_f64()?;
    let importance = rows.iter().find(|r| r["id"] == "q_importance")?;
    let p = importance["probabilities"].as_array()?;
    Some(Scores {
        keep,
        importance: importance["expected"].as_f64()?,
        upper: p.get(3)?.as_f64()? + p.get(4)?.as_f64()?,
    })
}
