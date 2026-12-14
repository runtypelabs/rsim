//! Admission for opt-in, operation-scoped model requests.
use crate::hosted_turn::{lowercase_hash, valid_grant};
use crate::protocol::RsimExecuteRunRequest;
use anyhow::{Result, ensure};
use rsim_core::decision::DecisionProviderSpec;
use rsim_core::inference::{INFERENCE_OPERATION_ID, InferenceGrant, MODEL_GATEWAY};
use rsim_core::spec::LlmSpec;

pub(crate) const NATIVE_REPAIR: &str = "native-repair-inference/v1";
pub(crate) const ATTEMPT_CACHE: &str = "attempt-episode-cache/v1";

pub(crate) fn bind(req: &mut RsimExecuteRunRequest) -> Result<Option<InferenceGrant>> {
    let requires = |name| req.required_capabilities.iter().any(|cap| cap == name);
    let attempt_cache = requires(ATTEMPT_CACHE);
    if attempt_cache {
        ensure!(
            requires(INFERENCE_OPERATION_ID)
                && requires("settled-costs/v1")
                && requires("execution-contract/v1")
                && !requires("run-judge-cache/v1")
                && !requires("rsim-paired/v1")
                && !requires(NATIVE_REPAIR)
                && req.use_cache
                && !req.save_simpacks
                && req.carried_episodes.is_empty()
                && req.cell_selection.is_none()
                && req.repair.is_none()
                && req.spec.target.is_native()
                && !req.spec.shared_entity_guards
                && req.spec.decision.is_none()
                && req.spec.variants.iter().all(|v| v.effective_target(&req.spec.target).is_native())
                && !rsim_core::frozen_grading::FrozenGrading::required(&req.spec),
            "attempt-episode-cache/v1 requires a fresh native inference run with settlement"
        );
    }
    let grading = rsim_core::frozen_grading::FrozenGrading::needs_gateway(&req.spec);
    if !req.required_capabilities.iter().any(|cap| cap == INFERENCE_OPERATION_ID) {
        ensure!(!grading, "frozen judge calls require operation-scoped inference");
        return Ok(None);
    }
    ensure!(req.required_capabilities.iter().any(|cap| cap == "bound-stream/v1"), "hosted inference requires a bound stream");
    ensure!(
        req.repair.is_none()
            || (req.spec.target.is_native() && !grading && req.required_capabilities.iter().any(|cap| cap == NATIVE_REPAIR))
            || (grading
                && req.spec.target.is_hosted_turn()
                && req.required_capabilities.iter().any(|cap| cap == rsim_core::repair::BOUND_REGRADE)),
        "sparse inference requires metered native repair or bound transcript regrading"
    );
    let spec = &req.spec;
    let bound = |url: &str, key: &str| url == MODEL_GATEWAY && key == "OPENAI_API_KEY";
    let model = match &spec.llm {
        LlmSpec::Mock { .. } => false,
        LlmSpec::OpenAi { base_url, api_key_env } if bound(base_url, api_key_env) => true,
        _ => anyhow::bail!("inference requires a bound model or mock"),
    };
    let decision = match &spec.decision_llm {
        None | Some(DecisionProviderSpec::Mock { .. }) => false,
        Some(DecisionProviderSpec::OpenAi { base_url, api_key_env }) if bound(base_url, api_key_env) => true,
        _ => anyhow::bail!("inference requires a bound decision model or mock"),
    };
    ensure!(spec.target.is_native() || spec.target.is_hosted_turn(), "unsupported inference target");
    ensure!(
        spec.variants.iter().all(|v| v.guards_file.is_none() && v.mutation.wire_hook.is_none()) && spec.trace_seeds_file.is_none(),
        "hosted inference requires inline inputs without external hooks"
    );
    if !model && !decision && !grading {
        ensure!(req.provider_api_keys.is_empty(), "unexpected mock inference grant");
        return Ok(None);
    }
    ensure!(std::env::var_os("RSIM_OFFLINE").is_none(), "hosted inference disabled offline");
    ensure!((!req.use_cache || attempt_cache) && !req.save_simpacks, "hosted inference forbids persistent caching and saved packs");
    ensure!(spec.budget_usd >= 0.000_001 && spec.episode_budget_usd >= 0.000_001, "hosted inference requires positive budgets");
    ensure!(
        req.required_capabilities.iter().any(|cap| cap == "execution-contract/v1")
            && req.execution_contract_digest.as_deref().is_some_and(lowercase_hash),
        "hosted inference requires a frozen execution contract"
    );
    let token = req.provider_api_keys.remove("OPENAI_API_KEY").unwrap_or_default();
    ensure!(req.provider_api_keys.is_empty() && valid_grant(req.run_id.as_deref().unwrap_or_default(), &token), "invalid inference grant");
    InferenceGrant::new(&token).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request() -> RsimExecuteRunRequest {
        serde_json::from_value(json!({
            "runId":"library", "useCache":false, "executionContractDigest":"a".repeat(64),
            "providerApiKeys":{"OPENAI_API_KEY":format!("library.{}","b".repeat(64))},
            "requiredCapabilities":[INFERENCE_OPERATION_ID,"bound-stream/v1","execution-contract/v1"],
            "spec":{
                "name":"demo","llm":{"kind":"open_ai","base_url":MODEL_GATEWAY,"api_key_env":"OPENAI_API_KEY"},
                "world":{},"variants":[],"scenarios":[]
            }
        }))
        .unwrap()
    }

    #[test]
    fn paid_judge_can_use_a_mock_agent_without_giving_the_agent_its_grant() {
        let mut req = request();
        req.spec.llm = serde_json::from_value(json!({"kind":"mock"})).unwrap();
        req.spec.target = serde_json::from_value(json!({"kind":"hosted_turn"})).unwrap();
        req.spec.scenarios.push(
            serde_json::from_value(json!({
                "id":"a","name":"hours","persona":"reader","goal":"check hours","opening_message":"open?",
                "frozen_grading":{"version":"frozen-grading/v1","accepted_terminations":["goal_met"],
                    "checks":[{"id":"criterion","rule":{"kind":"judge","role":"goal","routes":{},"per_call_limit_usd":0.001}}]}
            }))
            .unwrap(),
        );
        req.required_capabilities.retain(|cap| cap != INFERENCE_OPERATION_ID);
        assert!(bind(&mut req).is_err());
        req.required_capabilities.push(INFERENCE_OPERATION_ID.into());
        if std::env::var_os("RSIM_OFFLINE").is_none() {
            assert!(bind(&mut req).unwrap().is_some());
            assert!(req.provider_api_keys.is_empty());
        }
    }

    #[test]
    fn attempt_episode_cache_requires_explicit_negotiation() {
        let requested = || {
            let mut req = request();
            req.use_cache = true;
            req.required_capabilities.extend(["settled-costs/v1".into(), "attempt-episode-cache/v1".into()]);
            req
        };
        let invalid = |change: fn(&mut RsimExecuteRunRequest)| {
            let mut req = requested();
            change(&mut req);
            assert!(bind(&mut req).is_err());
        };
        invalid(|r| r.use_cache = false);
        invalid(|r| r.save_simpacks = true);
        invalid(|r| r.required_capabilities.retain(|c| c != "settled-costs/v1"));
        invalid(|r| r.required_capabilities.retain(|c| c != INFERENCE_OPERATION_ID));
        invalid(|r| r.required_capabilities.push("run-judge-cache/v1".into()));
        invalid(|r| r.spec.shared_entity_guards = true);
        invalid(|r| r.spec.target = serde_json::from_value(json!({"kind":"hosted_turn"})).unwrap());
        let mut req = requested();
        if std::env::var_os("RSIM_OFFLINE").is_none() {
            assert!(bind(&mut req).unwrap().is_some());
            assert!(req.provider_api_keys.is_empty());
        } else {
            assert!(bind(&mut req).is_err());
        }
    }

    #[test]
    fn model_binding_consumes_only_the_negotiated_run_grant() {
        let mut legacy = request();
        legacy.required_capabilities.clear();
        assert!(bind(&mut legacy).unwrap().is_none());
        assert_eq!(legacy.provider_api_keys.len(), 1);
        let mut current = request();
        if std::env::var_os("RSIM_OFFLINE").is_none() {
            assert!(bind(&mut current).unwrap().is_some());
            assert!(current.provider_api_keys.is_empty());
        } else {
            assert!(bind(&mut current).is_err());
        }
        let invalid = |change: fn(&mut RsimExecuteRunRequest)| {
            let mut req = request();
            change(&mut req);
            assert!(bind(&mut req).is_err());
        };
        invalid(|r| r.run_id = Some("stale".into()));
        invalid(|r| r.use_cache = true);
        invalid(|r| r.save_simpacks = true);
        invalid(|r| r.execution_contract_digest = None);
        invalid(|r| r.required_capabilities.retain(|c| c != "bound-stream/v1"));
        invalid(|r| r.spec.budget_usd = 0.0);
        invalid(|r| r.provider_api_keys.clear());
        invalid(|r| {
            r.provider_api_keys.insert("OTHER".into(), "unexpected".into());
        });
        invalid(|r| {
            r.spec.decision_llm =
                Some(DecisionProviderSpec::OpenAi { base_url: "http://127.0.0.1:1/v1".into(), api_key_env: "OPENAI_API_KEY".into() });
        });
    }
}
