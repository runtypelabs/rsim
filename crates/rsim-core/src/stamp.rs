use crate::frozen_grading::FrozenGrading;
use crate::spec::{RunSpec, ScenarioSpec, VariantSpec};
use crate::wire::canonical_json_string;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub const STAMP_SCHEMA: &str = "stamp/v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunStamp {
    pub schema: String,
    pub turns: TurnSetStamp,
    pub judge: JudgeStamp,
    pub arms: Vec<ArmStamp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnSetStamp {
    pub digest: String,
    pub scenarios: usize,
    pub trials: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgeStamp {
    pub model: String,
    pub prompt_version: String,
    pub checks_digest: String,
    pub checks: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmStamp {
    pub variant_id: String,
    pub is_baseline: bool,
    pub model: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolved_models: Vec<String>,
    pub prompt_digest: String,
    pub tools_digest: String,
}

#[must_use]
pub fn digest(value: &Value) -> String {
    hex::encode(Sha256::digest(canonical_json_string(value).as_bytes()))
}

fn scenarios_by_id(spec: &RunSpec) -> Vec<&ScenarioSpec> {
    let mut scenarios: Vec<&ScenarioSpec> = spec.scenarios.iter().collect();
    scenarios.sort_by(|a, b| a.id.cmp(&b.id));
    scenarios
}

fn turn_set_digest(spec: &RunSpec) -> String {
    let scenarios: Vec<Value> = scenarios_by_id(spec)
        .into_iter()
        .map(|scenario| {
            let mut value = serde_json::to_value(scenario).expect("a loaded scenario serializes to JSON, as saved packs do");
            if let Some(fields) = value.as_object_mut() {
                fields.remove("assertions");
                fields.remove("frozen_grading");
            }
            value
        })
        .collect();
    digest(&Value::Array(scenarios))
}

fn judge_checks_digest(spec: &RunSpec) -> String {
    let checks: Vec<Value> = scenarios_by_id(spec)
        .into_iter()
        .map(|s| json!({ "scenario_id": s.id, "assertions": s.assertions, "frozen_grading": s.frozen_grading }))
        .collect();
    digest(&json!({
        "prompt_version": crate::judge::JUDGE_PROMPT_VERSION,
        "system_prompt": crate::judge::JUDGE_SYSTEM_PROMPT,
        "judge_sample_rate": spec.judge_sample_rate,
        "grade_trace_seeds": spec.grade_trace_seeds,
        "scenarios": checks,
    }))
}

fn requested_model(variant: &VariantSpec, spec: &RunSpec) -> String {
    let written = variant.effective_model(&spec.llm);
    let mutation = &variant.mutation;
    let asked = mutation.model_override.clone().or_else(|| mutation.model_map.get(&written).cloned()).unwrap_or(written);
    crate::llm::sent_model(&spec.llm, &asked)
}

fn prompt_digest(variant: &VariantSpec) -> String {
    let mutation = &variant.mutation;
    digest(&json!({
        "system_prompt": variant.effective_system_prompt(),
        "system_append": mutation.system_append,
        "system_replace": mutation.system_replace,
        "system_text_replace": mutation.system_text_replace,
    }))
}

fn tools_digest(variant: &VariantSpec, spec: &RunSpec) -> String {
    digest(&json!({
        "tools": spec.world.tool_definitions(),
        "tool_surface": variant.tool_surface,
        "tool_description_overrides": variant.mutation.tool_description_overrides,
    }))
}

#[must_use]
pub fn stamp_run(spec: &RunSpec, judge_model: &str, resolved_models: &BTreeMap<String, BTreeSet<String>>) -> RunStamp {
    let arms = spec
        .variants
        .iter()
        .map(|variant| ArmStamp {
            variant_id: variant.id.clone(),
            is_baseline: variant.is_baseline,
            model: requested_model(variant, spec),
            resolved_models: resolved_models.get(&variant.id).map(|models| models.iter().cloned().collect()).unwrap_or_default(),
            prompt_digest: prompt_digest(variant),
            tools_digest: tools_digest(variant, spec),
        })
        .collect();
    RunStamp {
        schema: STAMP_SCHEMA.to_owned(),
        turns: TurnSetStamp { digest: turn_set_digest(spec), scenarios: spec.scenarios.len(), trials: spec.trials },
        judge: JudgeStamp {
            model: judge_model.to_owned(),
            prompt_version: crate::judge::JUDGE_PROMPT_VERSION.to_owned(),
            checks_digest: judge_checks_digest(spec),
            checks: spec
                .scenarios
                .iter()
                .map(|s| s.assertions.len() + s.frozen_grading.as_ref().map_or(0, FrozenGrading::check_count))
                .sum(),
        },
        arms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn showcase() -> RunSpec {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/showcase.toml");
        let mut spec = RunSpec::load(&path).expect("showcase fixture loads");
        let mut second = spec.scenarios[0].clone();
        second.id = "repeat_refund".into();
        second.opening_message = "Refund ORD-100 for me.".into();
        spec.scenarios.push(second);
        spec
    }

    fn stamp(spec: &RunSpec) -> RunStamp {
        stamp_run(spec, "simulated-judge", &BTreeMap::new())
    }

    fn digests(stamp: &RunStamp) -> Vec<(String, String)> {
        let mut out = vec![("turns".to_owned(), stamp.turns.digest.clone()), ("judge".to_owned(), stamp.judge.checks_digest.clone())];
        for arm in &stamp.arms {
            out.push((format!("{}.prompt", arm.variant_id), arm.prompt_digest.clone()));
            out.push((format!("{}.tools", arm.variant_id), arm.tools_digest.clone()));
        }
        out
    }

    fn changed(before: &RunStamp, after: &RunStamp) -> Vec<String> {
        digests(before).into_iter().zip(digests(after)).filter(|(a, b)| a.1 != b.1).map(|(a, _)| a.0).collect()
    }

    #[test]
    fn digests_are_full_length_and_deterministic() {
        let first = stamp(&showcase());
        assert_eq!(first, stamp(&showcase()));
        assert_eq!(first.schema, "stamp/v1");
        for (name, value) in digests(&first) {
            assert!(value.len() == 64 && value.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()), "{name}: {value}");
        }
        assert_eq!(first.arms.iter().map(|a| a.model.as_str()).collect::<Vec<_>>(), ["mock", "mock"]);
        assert_eq!((first.turns.scenarios, first.turns.trials), (2, 2));
        assert_ne!(first.arms[0].prompt_digest, first.arms[1].prompt_digest);
        assert_eq!(first.arms[0].tools_digest, first.arms[1].tools_digest);
    }

    #[test]
    fn each_input_moves_only_its_digest() {
        let base = showcase();
        let before = stamp(&base);

        let mut spec = base.clone();
        spec.variants[1].system_prompt.push_str(" Be brief.");
        assert_eq!(changed(&before, &stamp(&spec)), ["policy_checked.prompt"]);

        let mut spec = base.clone();
        spec.world.tools[0].description.push_str(" and status");
        assert_eq!(changed(&before, &stamp(&spec)), ["baseline.tools", "policy_checked.tools"]);

        let mut spec = base.clone();
        spec.variants[0].tool_surface.hide_tools.push("check_policy".into());
        assert_eq!(changed(&before, &stamp(&spec)), ["baseline.tools"]);

        let mut spec = base.clone();
        spec.scenarios[0].assertions.pop();
        assert_eq!(changed(&before, &stamp(&spec)), ["judge"]);

        let mut spec = base.clone();
        spec.scenarios[1].opening_message.push('?');
        assert_eq!(changed(&before, &stamp(&spec)), ["turns"]);

        let mut spec = base;
        spec.scenarios.reverse();
        assert_eq!(changed(&before, &stamp(&spec)), Vec::<String>::new());
    }

    #[test]
    fn model_names_follow_overrides_and_observations() {
        let mut spec = showcase();
        spec.variants[1].mutation.model_override = Some("forced".into());
        let observed = BTreeMap::from([("baseline".to_owned(), BTreeSet::from(["mock-2026".to_owned()]))]);
        let stamp = stamp_run(&spec, "simulated-judge", &observed);
        assert_eq!((stamp.arms[0].model.as_str(), stamp.arms[0].resolved_models.as_slice()), ("mock", ["mock-2026".to_owned()].as_slice()));
        assert_eq!((stamp.arms[1].model.as_str(), stamp.arms[1].resolved_models.len()), ("forced", 0));
        spec.llm = crate::spec::LlmSpec::Google {
            base_url: String::new(),
            api_key_env: String::new(),
            model_override: Some("gemini-fallback".into()),
        };
        spec.variants[0].mutation.model_override = Some("gemini-named".into());
        let sent = stamp_run(&spec, "simulated-judge", &observed);
        assert_eq!((sent.arms[0].model.as_str(), sent.arms[1].model.as_str()), ("gemini-named", "gemini-fallback"));
        let json = serde_json::to_value(&stamp).expect("stamp serializes");
        assert!(json["arms"][1].get("resolved_models").is_none());
    }

    #[test]
    fn digest_ignores_key_order_and_whitespace() {
        let a: Value = serde_json::from_str(r#"{"b": [1, {"y": 2, "x": "t"}], "a": null}"#).expect("json");
        let b: Value = serde_json::from_str(r#"{"a":null,"b":[1,{"x":"t","y":2}]}"#).expect("json");
        assert_eq!(digest(&a), digest(&b));
        assert_eq!(digest(&a), hex::encode(Sha256::digest(br#"{"a":null,"b":[1,{"x":"t","y":2}]}"#)));
    }
}
