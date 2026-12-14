use super::{Category, Citation, FrozenTermination, JudgeRole, Usage, Verdict};
use crate::intercept::RecordedToolCall;
use crate::llm::LlmBackend;
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct JudgeRequest<'a> {
    pub request_id: String,
    pub run_id: &'a str,
    pub episode_id: &'a str,
    pub variant_id: &'a str,
    pub scenario_id: &'a str,
    pub trial_index: usize,
    pub grader_index: usize,
    pub check_id: &'a str,
    pub role: JudgeRole,
    pub model: &'a str,
    pub attempt: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continuation: Option<&'a str>,
    pub termination: FrozenTermination,
    pub messages: &'a [Value],
    pub tool_calls: &'a [RecordedToolCall],
    pub turns: usize,
    pub tokens: u64,
    pub elapsed_ms: u64,
    pub cost_usd: f64,
    pub max_cost_usd: f64,
    pub checks: &'a [CheckFact],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CheckFact {
    pub grader_index: usize,
    pub passed: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct JudgeReply {
    pub request_id: String,
    pub requested_model: String,
    pub model_used: String,
    pub usage: Usage,
    pub outcome: Decision,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Decision {
    Verdict {
        verdict: Verdict,
        reasoning: String,
        evidence: Vec<Citation>,
        category: Option<Category>,
        #[serde(rename = "promptVersion")]
        prompt_version: u32,
    },
    Lookup {
        continuation: String,
    },
    Invalid {
        continuation: String,
    },
    ModelError {
        continuation: String,
    },
}

pub(super) enum Response {
    Settled(JudgeReply),
    Budget,
    EpisodeBudget,
    Busy,
}

pub(super) trait Transport {
    fn budget_gate(&self) -> crate::budget::RunBudgetSignal {
        crate::budget::RunBudgetSignal::default()
    }
    fn run_limit_reached(&self) {}
    fn send(&self, request: &JudgeRequest<'_>) -> impl Future<Output = Result<Response>> + Send;
}

impl Transport for LlmBackend {
    fn budget_gate(&self) -> crate::budget::RunBudgetSignal {
        self.run_budget.clone()
    }

    fn run_limit_reached(&self) {
        self.run_budget.exhaust();
    }

    async fn send(&self, request: &JudgeRequest<'_>) -> Result<Response> {
        use crate::inference::{BudgetScope, Route};
        use crate::spec::budget_microusd;
        let inference = self.judge_inference.as_ref().ok_or_else(|| anyhow::anyhow!("missing judge operation grant"))?;
        // The bound conversation already owns the original transcript and tool evidence.
        let bound = JudgeRequest { messages: &[], tool_calls: &[], ..request.clone() };
        let reply = match inference.send(Route::Judge, &serde_json::to_value(bound)?, Some(budget_microusd(request.max_cost_usd))).await {
            Ok(reply) => reply,
            Err(failure) if failure.usage.as_ref().is_some_and(|u| u.cost_microdollars == 0) => {
                return Ok(match failure.budget {
                    Some(BudgetScope::Run) => Response::Budget,
                    Some(BudgetScope::Episode) => Response::EpisodeBudget,
                    None => Response::Busy,
                });
            }
            Err(_) => bail!("judge request did not return a confirmed result"),
        };
        let settled: JudgeReply = serde_json::from_value(reply.body).map_err(|_| anyhow::anyhow!("invalid judge reply"))?;
        ensure!(budget_microusd(settled.usage.cost_usd) == reply.usage.cost_microdollars, "judge usage did not match its cost receipt");
        Ok(Response::Settled(settled))
    }
}
