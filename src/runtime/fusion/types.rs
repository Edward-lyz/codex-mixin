use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum CascadeVerdict {
    Accept,
    Repair,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct CascadeJudgeResult {
    pub(super) score: u8,
    #[serde(default)]
    pub(super) verdict: Option<CascadeVerdict>,
    #[serde(default)]
    pub(super) issues: Vec<String>,
    #[serde(default)]
    pub(super) repair_guidance: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum CritiqueVerdict {
    Approve,
    Revise,
}

/// The result's origin is known to the gateway, never taken from model text.
pub(super) enum ObservationOrigin {
    FileFromStart(String),
    Diff,
    Other,
}

pub(super) struct CriticObservation {
    pub(super) label: String,
    pub(super) origin: ObservationOrigin,
    pub(super) output: String,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum QuoteMatch {
    SourceLine(usize),
    AddedLine,
}

/// Keep a counterexample and its proposed correction together.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct CritiqueFinding {
    #[serde(default, alias = "location")]
    pub(super) path: String,
    #[serde(default)]
    pub(super) symbol: String,
    #[serde(default)]
    pub(super) quote: String,
    #[serde(default, alias = "input")]
    pub(super) trigger: String,
    #[serde(default)]
    pub(super) expected: String,
    #[serde(default, alias = "observed")]
    pub(super) actual: String,
    #[serde(default, alias = "suggestion")]
    pub(super) fix: String,
    #[serde(default, alias = "verification")]
    pub(super) check: String,
    #[serde(skip)]
    pub(super) quote_match: Option<QuoteMatch>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct CritiqueReview {
    pub(super) verdict: CritiqueVerdict,
    #[serde(default)]
    pub(super) findings: Vec<CritiqueFinding>,
    #[serde(default)]
    pub(super) issues: Vec<String>,
    #[serde(default, alias = "recommendations")]
    pub(super) suggestions: Vec<String>,
    #[serde(default)]
    pub(super) evidence: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) summary: String,
}

impl CritiqueReview {
    pub(super) fn is_clean_approval(&self) -> bool {
        self.verdict == CritiqueVerdict::Approve
            && self.findings.is_empty()
            && self.issues.iter().all(|issue| issue.trim().is_empty())
            && self.suggestions.iter().all(|item| item.trim().is_empty())
    }
}

#[derive(Debug)]
pub(super) struct FusionDetail {
    pub(super) title: String,
    pub(super) text: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FusionCriticStatus {
    Completed,
    Failed,
}

#[derive(Debug)]
pub(super) struct FusionCascadeDetail {
    pub(super) rule_id: String,
    pub(super) draft_model: String,
    pub(super) judge_model: String,
    pub(super) repair_model: Option<String>,
    pub(super) score: Option<u8>,
    pub(super) threshold: u8,
    pub(super) accepted: bool,
    pub(super) summary: String,
}

#[derive(Debug)]
pub(super) struct FusionCritiqueMember {
    pub(super) index: usize,
    pub(super) model: String,
    pub(super) status: FusionCriticStatus,
    pub(super) verdict: Option<CritiqueVerdict>,
    pub(super) text: String,
}

#[derive(Debug)]
pub(super) struct RenderedFusionDetail {
    pub(super) item: Value,
    pub(super) events: Vec<Bytes>,
}
