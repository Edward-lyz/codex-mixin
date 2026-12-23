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
#[derive(Clone, Debug)]
pub(super) enum ObservationOrigin {
    /// `read_file` from byte offset 0: line numbers are absolute.
    FileFromStart(String),
    /// `read_file` from a later offset: the quote can be confirmed, but the
    /// absolute line number is unknown to the gateway.
    FileSlice(String),
    Diff,
    Other,
}

#[derive(Clone, Debug)]
pub(super) struct CriticObservation {
    pub(super) label: String,
    pub(super) origin: ObservationOrigin,
    pub(super) output: String,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum QuoteMatch {
    /// Unique hit in a full-prefix read: 1-based absolute line.
    SourceLine(usize),
    /// Unique hit in a mid-file slice: the line exists, the number is unknown.
    PartialRead,
    /// The quote appears more than once in the same file.
    MatchedAmbiguous,
    AddedLine,
    ContextLine,
    RemovedLine,
}

impl QuoteMatch {
    /// Whether this match pins the quoted line to a place the gateway can
    /// point at. An ambiguous quote is not an anchor.
    pub(super) fn is_anchored(self) -> bool {
        !matches!(self, QuoteMatch::MatchedAmbiguous)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum FindingSeverity {
    #[default]
    Blocking,
    NonBlocking,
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
    /// Only a blocking finding that is anchored in observed source may force a
    /// repair pass. Missing severity means blocking, so older critics keep
    /// their veto power.
    #[serde(default)]
    pub(super) severity: FindingSeverity,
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
    /// Whether this review earns another author pass. `parse_critique_review`
    /// only keeps `Revise` when at least one blocking finding is anchored in
    /// observed source, so the verdict alone is the decision.
    pub(super) fn requires_repair(&self) -> bool {
        self.verdict == CritiqueVerdict::Revise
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
