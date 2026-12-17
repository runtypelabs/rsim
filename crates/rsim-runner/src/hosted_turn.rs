//! Run-scoped target transport. The caller cannot select a URL, credential name,
//! redirect, retry policy or alternate proxy. No turn is safe to repeat after a transport failure.

use crate::protocol::RsimExecuteRunRequest;
use anyhow::{Result, anyhow, ensure};
use futures::future::BoxFuture;
use reqwest::{Client, header::HeaderValue};
use rsim_core::frozen_grading::FrozenGrading;
use rsim_core::frozen_user::{FROZEN_USER, UserReceipt, UserRequest};
use rsim_core::hosted_safety::{SafetyReceipt, SafetyRequest, TARGET_SAFETY};
use rsim_core::hosted_state::{StateReceipt, StateRequest, TARGET_STATE};
use rsim_core::hosted_turn::{
    BudgetReceipt, BudgetRequest, HostedOrder, HostedTurn, HostedTurnBinding, HostedTurnRequest, TARGET_BUDGET, TARGET_GRADING_EVIDENCE,
    TARGET_NAMES, TARGET_OBSERVATIONS, TARGET_PRIVATE_TRACE, TARGET_PROCESS, TARGET_REPLAY_BRANCH, TARGET_REPLAY_REPLY,
    TARGET_REPLAY_TOOLS, TARGET_SCENARIO_ORDER, TARGET_STUB_GRADING, TARGET_TURNS, TARGET_VARIANT_ORDER, validate_hosted_target,
};
use rsim_core::inference::MODEL_GATEWAY as GATEWAY;
use std::{sync::Arc, time::Duration};

const TOKEN: &str = "RSIM_TARGET_TOKEN";
pub(crate) const OBSERVED_COST: &str = "target-turns/observed-cost-v1";
const REPLY_LIMIT: usize = 4 * 1024 * 1024;

fn reject_grant_echo(body: &str, grant: &str) -> Result<()> {
    fn contains(value: &serde_json::Value, grant: &str) -> bool {
        match value {
            serde_json::Value::String(s) => s.contains(grant),
            serde_json::Value::Array(items) => items.iter().any(|item| contains(item, grant)),
            serde_json::Value::Object(fields) => fields.iter().any(|(name, item)| name.contains(grant) || contains(item, grant)),
            _ => false,
        }
    }
    ensure!(!body.contains(grant), "invalid hosted turn receipt");
    // A grant contains only ASCII word characters, '-' and '.'. Unicode
    // escapes can conceal those bytes until the runner decodes the receipt.
    if body.contains(r"\u") {
        let value = serde_json::from_str(body).map_err(|_| anyhow!("invalid hosted turn receipt"))?;
        ensure!(!contains(&value, grant), "invalid hosted turn receipt");
    }
    Ok(())
}

#[derive(Clone, Default)]
pub(crate) struct HostedTurns {
    pub enabled: bool,
    pub frozen_user: bool,
    pub state: bool,
    #[cfg(test)]
    loopback: Option<std::net::SocketAddr>,
}

impl HostedTurns {
    pub(crate) fn from_env() -> Self {
        let enabled = std::env::var("RSIM_HOSTED_TARGET_TURNS").as_deref() == Ok("1") && std::env::var_os("RSIM_OFFLINE").is_none();
        Self {
            enabled,
            frozen_user: enabled && std::env::var("RSIM_HOSTED_FROZEN_USER").as_deref() == Ok("1"),
            state: enabled && std::env::var("RSIM_HOSTED_TARGET_STATE").as_deref() == Ok("1"),
            #[cfg(test)]
            loopback: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(addr: std::net::SocketAddr) -> Self {
        assert!(addr.ip().is_loopback());
        Self { enabled: true, frozen_user: true, state: true, loopback: Some(addr) }
    }
}

pub(crate) fn lowercase_hash(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
}

pub(crate) fn valid_grant(run_id: &str, bearer: &str) -> bool {
    bearer.split_once('.').is_some_and(|(scope, mac)| {
        scope == run_id
            && (1..=255).contains(&scope.len())
            && scope.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            && lowercase_hash(mac)
    })
}

struct TurnEvidence {
    process: bool,
    grading: bool,
    observations: bool,
}

struct TargetBinding {
    http: Client,
    authorization: HeaderValue,
    run_id: String,
    user_timeout: Option<Duration>,
    budget: bool,
    order: Option<HostedOrder>,
    state: bool,
    aliases: bool,
    evidence: TurnEvidence,
    private_trace: bool,
    safety: bool,
    #[cfg(test)]
    loopback: Option<std::net::SocketAddr>,
}

pub(crate) fn validate_replay_replies(req: &RsimExecuteRunRequest) -> Result<()> {
    let committed = req.required_capabilities.iter().any(|cap| cap == TARGET_REPLAY_REPLY);
    let branches = req.required_capabilities.iter().any(|cap| cap == TARGET_REPLAY_BRANCH);
    let mut has_branch = false;
    let mut found = false;
    for scenario in &req.spec.scenarios {
        let Some(seed) = scenario.trace_seed.as_ref() else { continue };
        let commitment = seed.recorded_outcome.reply_commitment.as_ref();
        ensure!(committed == commitment.is_some(), "replay reply capability mismatch");
        if let Some(proof) = commitment {
            found = true;
            let branching = seed.mode != rsim_core::trace_replay::TraceSeedMode::Replay;
            has_branch |= branching;
            ensure!(
                scenario.frozen_grading.as_ref().is_some_and(FrozenGrading::uses_replay_tools)
                    && branching == scenario.frozen_user.is_some()
                    && proof.matches_scope(req.run_id.as_deref().unwrap_or_default(), &seed.id)
                    && seed.recorded_outcome.final_output.is_empty()
                    && seed.recorded_model_calls.is_empty()
                    && seed.recorded_tool_calls.iter().all(|call| call.output.is_none() && call.error_text.is_none())
                    && seed.opening_messages.len() <= 1
                    && seed.opening_messages.iter().all(|message| {
                        message["role"] == "user" && message["content"].is_string() && message.as_object().is_some_and(|m| m.len() == 2)
                    })
                    && seed.recorded_follow_up_turns.iter().all(|turn| turn.recorded_assistant_reply.is_none()),
                "invalid replay reply commitment"
            );
        }
    }
    ensure!(!committed || found, "missing replay reply commitment");
    ensure!(branches == has_branch, "replay branch capability mismatch");
    Ok(())
}

pub(crate) fn bind(req: &mut RsimExecuteRunRequest, config: &HostedTurns) -> Result<Option<Arc<dyn HostedTurnBinding>>> {
    let requested = req.required_capabilities.iter().any(|cap| cap == TARGET_TURNS);
    if req.required_capabilities.iter().any(|cap| cap == OBSERVED_COST) {
        ensure!(
            config.enabled && requested && req.spec.target.is_hosted_turn() && req.repair.is_none(),
            "observed costs require fresh hosted turns"
        );
    }
    let mut order = None;
    for name in &req.required_capabilities {
        let requested_order = match name.as_str() {
            TARGET_SCENARIO_ORDER => HostedOrder::Scenario,
            TARGET_VARIANT_ORDER => HostedOrder::Variant,
            _ => continue,
        };
        ensure!(order.is_none() && requested && req.repair.is_none(), "expected one order for fresh hosted turns");
        requested_order.validate(&req.spec, req.cell_selection.as_ref().is_some_and(|cells| cells.deferred.is_some()))?;
        order = Some(requested_order);
    }
    let grade_stubs = FrozenGrading::requires_stub_grading(&req.spec);
    ensure!(grade_stubs == req.required_capabilities.iter().any(|cap| cap == TARGET_STUB_GRADING), "stub grading capability mismatch");
    ensure!(!grade_stubs || (requested && req.repair.is_none()), "stub grading requires fresh hosted turns");
    let grading_evidence = FrozenGrading::requires_grading_evidence(&req.spec);
    ensure!(
        (grading_evidence && req.repair.is_none()) == req.required_capabilities.iter().any(|cap| cap == TARGET_GRADING_EVIDENCE),
        "grading evidence capability mismatch"
    );
    ensure!(!grading_evidence || req.spec.target.is_hosted_turn(), "grading evidence requires a bound target");
    let private_trace = FrozenGrading::requires_private_trace(&req.spec);
    ensure!(
        private_trace == req.required_capabilities.iter().any(|cap| cap == TARGET_PRIVATE_TRACE)
            && (!private_trace || (requested && req.repair.is_none())),
        "private trace capability mismatch"
    );
    let observations = FrozenGrading::requires_observations(&req.spec);
    let replay = FrozenGrading::requires_replay_tools(&req.spec);
    ensure!(replay == req.required_capabilities.iter().any(|cap| cap == TARGET_REPLAY_TOOLS), "replay tool capability mismatch");
    ensure!(!replay || (requested && req.repair.is_none()), "replay tool evidence requires fresh hosted turns");
    validate_replay_replies(req)?;
    ensure!(
        (observations && req.repair.is_none()) == req.required_capabilities.iter().any(|cap| cap == TARGET_OBSERVATIONS),
        "turn observations capability mismatch"
    );
    ensure!(!observations || req.spec.target.is_hosted_turn(), "turn observations require a bound target");
    let safety = FrozenGrading::requires_safety(&req.spec);
    ensure!(safety == req.required_capabilities.iter().any(|cap| cap == TARGET_SAFETY), "safety capability mismatch");
    ensure!(!safety || (req.spec.target.is_hosted_turn() && req.repair.is_none()), "safety checks require a fresh bound target");
    let budget = req.required_capabilities.iter().any(|cap| cap == TARGET_BUDGET);
    ensure!(
        !budget || (requested && req.repair.is_none() && req.spec.target.is_hosted_turn()),
        "a bound episode budget requires fresh hosted turns"
    );
    if req.required_capabilities.iter().any(|cap| cap == rsim_core::repair::BOUND_REGRADE) {
        ensure!(
            config.enabled
                && req.spec.target.is_hosted_turn()
                && req.repair.is_some()
                && !requested
                && !req.provider_api_keys.contains_key(TOKEN),
            "bound regrading cannot use a target grant"
        );
        validate_hosted_target(&req.spec)?;
        return Ok(None);
    }
    let has_user = req.spec.scenarios.iter().any(|scenario| scenario.frozen_user.is_some());
    ensure!(has_user == req.required_capabilities.iter().any(|cap| cap == FROZEN_USER), "frozen user capability mismatch");
    ensure!(!has_user || (config.frozen_user && req.spec.target.is_hosted_turn()), "frozen user requires a bound target");
    let state = rsim_core::hosted_state::required(&req.spec);
    ensure!(state == req.required_capabilities.iter().any(|cap| cap == TARGET_STATE), "state capability mismatch");
    ensure!(!state || (config.state && req.spec.target.is_hosted_turn()), "state grading requires a bound target");
    let process = FrozenGrading::requires_process_evidence(&req.spec);
    ensure!(process == req.required_capabilities.iter().any(|cap| cap == TARGET_PROCESS), "process evidence capability mismatch");
    let aliases = FrozenGrading::requires_tool_aliases(&req.spec);
    ensure!(aliases == req.required_capabilities.iter().any(|cap| cap == TARGET_NAMES), "tool alias capability mismatch");
    ensure!(!aliases || req.spec.target.is_hosted_turn(), "tool aliases require a bound target");
    let token = req.provider_api_keys.remove(TOKEN);
    if !req.spec.target.is_hosted_turn() {
        ensure!(!requested && token.is_none(), "unexpected hosted target capability or grant");
        return Ok(None);
    }
    ensure!(config.enabled && requested, "hosted turns are not enabled or requested");
    ensure!(!req.use_cache && !req.save_simpacks && req.carried_episodes.is_empty(), "hosted turns require a fresh, uncached run");
    ensure!(
        req.required_capabilities.iter().any(|cap| cap == "execution-contract/v1")
            && req.execution_contract_digest.as_deref().is_some_and(lowercase_hash),
        "hosted turns require a frozen execution contract"
    );
    let run_id = req.run_id.as_deref().unwrap_or_default();
    let token = token.unwrap_or_default();
    ensure!(valid_grant(run_id, &token), "missing or invalid hosted target grant");
    validate_hosted_target(&req.spec)?;

    if rsim_core::frozen_grading::FrozenGrading::needs_gateway(&req.spec) {
        // Leave only the independent judge grant for inference admission. Never
        // allow the target's bearer to double as a model credential.
        ensure!(
            req.provider_api_keys.len() == 1
                && req.provider_api_keys.get("OPENAI_API_KEY").is_some_and(|key| *key != token && valid_grant(run_id, key)),
            "expected a separate judge grant"
        );
    } else {
        ensure!(req.provider_api_keys.is_empty(), "unexpected keys for hosted target");
    }

    let mut authorization = HeaderValue::from_str(&format!("Bearer {token}"))?;
    authorization.set_sensitive(true);
    let http = Client::builder()
        .user_agent(concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION")))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(|_| anyhow!("could not initialize hosted turn transport"))?;
    Ok(Some(Arc::new(TargetBinding {
        http,
        authorization,
        run_id: run_id.to_owned(),
        budget,
        order,
        state,
        aliases,
        evidence: TurnEvidence { process, grading: grading_evidence, observations },
        private_trace,
        safety,
        user_timeout: has_user.then(|| Duration::from_secs(crate::serve::hosted_timeout_secs(None, req.spec.llm_timeout_secs).1)),
        #[cfg(test)]
        loopback: config.loopback,
    })))
}

impl HostedTurnBinding for TargetBinding {
    fn episode_order(&self) -> Option<HostedOrder> {
        self.order
    }

    fn budget<'a>(&'a self, input: &'a BudgetRequest<'a>) -> BoxFuture<'a, Result<Option<BudgetReceipt>>> {
        Box::pin(async move {
            if !self.budget {
                return Ok(None);
            }
            let (status, receipt): (_, BudgetReceipt) = self.post("budget", input.run_id, input).await?;
            ensure!(status == 200, "unexpected episode budget status");
            Ok(Some(receipt))
        })
    }

    fn execute<'a>(&'a self, input: &'a HostedTurnRequest<'a>) -> BoxFuture<'a, Result<HostedTurn>> {
        Box::pin(async move { Ok(self.post("turn", input.run_id, input).await?.1) })
    }

    fn simulate<'a>(&'a self, input: &'a UserRequest<'a>) -> BoxFuture<'a, Result<UserReceipt>> {
        Box::pin(async move {
            let timeout = self.user_timeout.ok_or_else(|| anyhow!("frozen user was not negotiated"))?;
            tokio::time::timeout(timeout, self.post("user", input.run_id, input))
                .await
                .map_err(|_| anyhow!("simulator timed out; outcome unknown"))?
                .map(|(_, receipt)| receipt)
        })
    }

    fn supports_state(&self) -> bool {
        self.state
    }

    fn supports_process(&self) -> bool {
        self.evidence.process
    }

    fn supports_tool_aliases(&self) -> bool {
        self.aliases
    }

    fn supports_grading_evidence(&self) -> bool {
        self.evidence.grading
    }

    fn supports_private_trace(&self) -> bool {
        self.private_trace
    }

    fn supports_observations(&self) -> bool {
        self.evidence.observations
    }

    fn supports_safety(&self) -> bool {
        self.safety
    }

    fn read_safety<'a>(&'a self, input: &'a SafetyRequest<'a>) -> BoxFuture<'a, Result<SafetyReceipt>> {
        Box::pin(async move {
            ensure!(self.safety, "safety reader was not negotiated");
            let (status, receipt) = self.post("safety", input.run_id, input).await?;
            ensure!(status == 200, "unexpected safety receipt status");
            Ok(receipt)
        })
    }

    fn read_state<'a>(&'a self, input: &'a StateRequest<'a>) -> BoxFuture<'a, Result<StateReceipt>> {
        Box::pin(async move {
            ensure!(self.state, "state reader was not negotiated");
            let (status, receipt): (_, StateReceipt) = self.post("state", input.run_id, input).await?;
            receipt.validate_status(status)?;
            Ok(receipt)
        })
    }
}

impl TargetBinding {
    async fn post<T: serde::Serialize, U: serde::de::DeserializeOwned>(
        &self,
        route: &'static str,
        run_id: &str,
        input: &T,
    ) -> Result<(u16, U)> {
        ensure!(self.run_id == run_id, "target grant scope mismatch");
        let url = format!("{GATEWAY}/target/{route}");
        #[cfg(test)]
        let url = self.loopback.map_or(url, |addr| format!("http://{addr}/v1/target/{route}"));
        let mut response = self
            .http
            .post(url)
            .header(reqwest::header::AUTHORIZATION, self.authorization.clone())
            .json(input)
            .send()
            .await
            .map_err(|_| anyhow!("hosted turn unavailable; outcome unknown"))?;
        let status = response.status().as_u16();
        if status == 503
            && matches!(route, "budget" | "turn" | "user")
            && response.headers().get_all("x-rsim-pre-dispatch").iter().map(HeaderValue::as_bytes).eq([b"true".as_slice()])
        {
            return Err(rsim_core::hosted_turn::UnsentEpisode.into());
        }
        ensure!(
            response.status().is_success() || (route == "state" && matches!(status, 422 | 502)),
            "hosted turn rejected (HTTP {status})"
        );
        ensure!(
            response.content_length().is_none_or(|len| len <= u64::try_from(REPLY_LIMIT).expect("usize fits in u64 on supported targets")),
            "hosted turn exceeded reply limit"
        );
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| anyhow!("incomplete hosted turn receipt"))? {
            ensure!(chunk.len() <= REPLY_LIMIT - bytes.len(), "hosted turn exceeded reply limit");
            bytes.extend_from_slice(&chunk);
        }
        let body = std::str::from_utf8(&bytes).map_err(|_| anyhow!("invalid hosted turn receipt"))?;
        let grant = self.authorization.to_str()?.trim_start_matches("Bearer ");
        reject_grant_echo(body, grant)?;
        let receipt = serde_json::from_str(body).map_err(|_| anyhow!("invalid hosted turn receipt"))?;
        Ok((status, receipt))
    }
}
