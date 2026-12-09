use super::*;

#[derive(Debug)]
pub(super) struct PanelResult {
    pub(super) index: usize,
    pub(super) model: String,
    pub(super) text: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PanelAnalysis {
    pub(super) findings: Vec<String>,
    pub(super) risks: Vec<String>,
    pub(super) recommendations: Vec<String>,
    pub(super) evidence: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct JudgeSynthesis {
    pub(super) points: Vec<JudgeSynthesisPoint>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct JudgeSynthesisPoint {
    pub(super) title: String,
    pub(super) body: String,
}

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

impl CascadeJudgeResult {
    pub(super) fn should_accept(&self, threshold: u8) -> bool {
        if self.verdict == Some(CascadeVerdict::Repair) {
            return false;
        }
        self.score >= threshold
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum CritiqueVerdict {
    Approve,
    Revise,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct CritiqueReview {
    pub(super) verdict: CritiqueVerdict,
    #[serde(default)]
    pub(super) issues: Vec<String>,
    #[serde(default)]
    pub(super) suggestions: Vec<String>,
    #[serde(default)]
    pub(super) evidence: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) summary: String,
}

impl CritiqueReview {
    pub(super) fn is_clean_approval(&self) -> bool {
        self.verdict == CritiqueVerdict::Approve
            && self.issues.iter().all(|issue| issue.trim().is_empty())
    }
}

#[derive(Debug)]
pub(super) struct FusionDetail {
    pub(super) title: String,
    pub(super) text: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FusionPanelStatus {
    Completed,
    Failed,
}

#[derive(Debug)]
pub(super) struct FusionPanelDetail {
    pub(super) index: usize,
    pub(super) model: String,
    pub(super) runner: Option<&'static str>,
    pub(super) status: FusionPanelStatus,
    pub(super) text: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FusionJudgeStatus {
    Completed,
    Failed,
    TimedOut,
    Skipped,
}

impl FusionJudgeStatus {
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Completed => "Completed",
            Self::Failed => "Failed",
            Self::TimedOut => "Timed Out",
            Self::Skipped => "Skipped",
        }
    }
}

#[derive(Debug)]
pub(super) struct FusionJudgeDetail {
    pub(super) model: String,
    pub(super) status: FusionJudgeStatus,
    pub(super) text: String,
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
    pub(super) status: FusionPanelStatus,
    pub(super) verdict: Option<CritiqueVerdict>,
    pub(super) text: String,
}

#[derive(Debug)]
pub(super) struct RenderedFusionDetail {
    pub(super) item: Value,
    pub(super) events: Vec<Bytes>,
}
