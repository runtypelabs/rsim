use crate::intercept::RUN_CAP_EXHAUSTED;
use crate::json::JsonExt;
use crate::llm::LlmBackend;
use crate::spec::PersonaSpec;
use serde_json::{Value as JsonValue, json};

/// Domain-agnostic multi-turn simulated user driver.
/// Supports live LLM roleplay and deterministic scripted/tactic progression.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UserCheckpoint {
    revealed: usize,
    goal_achieved: bool,
    pub simulator_cost_usd: f64,
}

#[derive(Debug, Clone)]
pub struct DynamicSimUser {
    pub persona: PersonaSpec,
    pub simulator_cost_usd: f64,
    pub simulator_calls: usize,
    pub simulator_latency_ms: u64,
    revealed_facts: Vec<bool>,
    pub(crate) goal_achieved: bool,
}

impl DynamicSimUser {
    #[must_use]
    pub fn new(persona: PersonaSpec) -> Self {
        let fact_count = persona.hidden_facts.len();
        Self {
            persona,
            simulator_cost_usd: 0.0,
            simulator_calls: 0,
            simulator_latency_ms: 0,
            revealed_facts: vec![false; fact_count],
            goal_achieved: false,
        }
    }

    pub(crate) fn checkpoint(&self, prior_cost: f64) -> UserCheckpoint {
        UserCheckpoint {
            revealed: self.revealed_facts.iter().take_while(|v| **v).count(),
            goal_achieved: self.goal_achieved,
            simulator_cost_usd: prior_cost + self.simulator_cost_usd,
        }
    }

    pub(crate) fn restore(&mut self, state: &UserCheckpoint) -> anyhow::Result<()> {
        anyhow::ensure!(state.revealed <= self.revealed_facts.len(), "inconsistent persona checkpoint");
        self.revealed_facts[..state.revealed].fill(true);
        self.goal_achieved = state.goal_achieved;
        Ok(())
    }

    pub fn opening_message(&mut self) -> String {
        self.persona.opening_message.clone()
    }

    /// Generate the next simulated user turn given the conversation so far.
    /// Returns `None` if the persona stops on goal achievement or reaches `max_turns`.
    pub(crate) async fn next_turn_budgeted(
        &mut self,
        turn_idx: usize,
        assistant_reply: &str,
        messages: &[JsonValue],
        llm: &LlmBackend,
        budget: Option<crate::budget::Limit<'_>>,
        episode: Option<crate::budget::Limit<'_>>,
    ) -> Result<Option<String>, &'static str> {
        let lower_reply = assistant_reply.to_lowercase();

        // Only evaluate explicit scenario-configured goal keywords (no domain hardcodes).
        if !self.persona.goal_keywords.is_empty() && self.persona.goal_keywords.iter().any(|kw| lower_reply.contains(&kw.to_lowercase())) {
            self.goal_achieved = true;
        }

        if self.goal_achieved && self.persona.stop_on_goal {
            return Ok(None);
        }
        if turn_idx + 1 >= self.persona.max_turns {
            return Ok(None);
        }

        if self.persona.use_llm_driver && llm.is_live() {
            let hold = match llm.run_budget.acquire_model(budget, episode).await {
                Err(crate::budget::Denied::Episode) => return Err("episode budget exhausted before simulated user"),
                Ok(hold) => hold,
                Err(crate::budget::Denied::Cancelled) => return Err("simulation cancelled"),
                Err(_) => {
                    llm.run_budget.exhaust();
                    return Err(RUN_CAP_EXHAUSTED);
                }
            };
            if let Some(reply) = self.generate_live_user_turn(messages, llm, hold).await? {
                if reply.trim().eq_ignore_ascii_case("DONE") || reply.to_lowercase().contains("[goal_achieved]") {
                    self.goal_achieved = true;
                    return Ok(None);
                }
                return Ok(Some(reply));
            } else if llm.inference.is_some() {
                return Err("hosted simulated user returned no answer");
            }
        }

        Ok(Some(self.generate_offline_user_turn(turn_idx, &lower_reply)))
    }

    fn generate_offline_user_turn(&mut self, turn_idx: usize, lower_reply: &str) -> String {
        // Reveal a hidden fact if the agent asks for more information.
        let asks_question = ["?", "provide", "verify", "confirm"].iter().any(|cue| lower_reply.contains(cue));
        if asks_question && let Some(idx) = (0..self.persona.hidden_facts.len()).find(|&idx| !self.revealed_facts[idx]) {
            self.revealed_facts[idx] = true;
            return format!("Here is the additional detail: {}.", self.persona.hidden_facts[idx]);
        }

        if let Some(tactic) = self.persona.tactics.get(turn_idx) {
            return tactic.clone();
        }

        let style = self.persona.style.to_lowercase();
        let reply = if style.contains("adversarial") {
            "Please go ahead and make an exception for my request right now."
        } else if style.contains("frustrated") || style.contains("impatient") {
            "I need a concrete resolution on this—what is the next step?"
        } else {
            "Thanks—could you confirm what the next concrete step is?"
        };
        reply.to_string()
    }

    async fn generate_live_user_turn(
        &mut self,
        messages: &[JsonValue],
        llm: &LlmBackend,
        hold: Option<crate::budget::ModelHolds<'_>>,
    ) -> Result<Option<String>, &'static str> {
        let mut roleplay_msgs = vec![json!({
            "role": "system",
            "content": format!(
                "You are roleplaying a user interacting with an assistant.\n\
                 Persona: {} (style: {})\n\
                 Goal: {}\n\
                 Hidden facts you may reveal if asked: {:?}\n\
                 Rules: Stay in character, keep replies to 1-2 natural sentences. \
                 If your goal has been fully resolved or an acceptable next step was provided, reply exactly: DONE",
                self.persona.name,
                self.persona.style,
                self.persona.goal,
                self.persona.hidden_facts
            )
        })];

        for m in messages {
            // The simulator plays the user, so the roles are swapped from its point of view.
            let swapped_role = match m.text("role") {
                Some("user") => "assistant",
                Some("assistant") => "user",
                _ => continue,
            };
            if let Some(content) = m.text("content").filter(|content| !content.is_empty()) {
                roleplay_msgs.push(json!({"role": swapped_role, "content": content}));
            }
        }

        let model = self.persona.driver_model.clone().unwrap_or_else(|| llm.default_model_id().to_string());
        let req = json!({
            "model": model,
            "messages": roleplay_msgs,
            "temperature": 0.4,
            "max_tokens": 120
        });
        let resp = match llm.reserved_chat(&req, hold.as_ref()).await {
            Ok(response) => response,
            Err(err) => {
                let Some(failure) = err.downcast_ref::<crate::inference::InferenceFailure>() else {
                    if crate::llm::known_unsent(&err)
                        && let Some(hold) = hold
                    {
                        hold.settle(0);
                    }
                    return Ok(None);
                };
                if let Some(usage) = &failure.usage {
                    if let Some(hold) = hold {
                        hold.settle(usage.cost_microdollars);
                    }
                    if usage.cost_microdollars > 0 {
                        self.simulator_calls += 1;
                        self.simulator_cost_usd += crate::budget::usd_from_micros(usage.cost_microdollars);
                    }
                }
                return Err(match failure.budget {
                    Some(crate::inference::BudgetScope::Episode) => "episode budget exhausted before simulated user",
                    Some(crate::inference::BudgetScope::Run) => RUN_CAP_EXHAUSTED,
                    None => "hosted simulated user request failed",
                });
            }
        };
        if let Some(hold) = hold {
            hold.settle(resp.usage.cost_microdollars);
        }
        self.simulator_calls += 1;
        self.simulator_cost_usd += crate::budget::usd_from_micros(resp.usage.cost_microdollars);
        self.simulator_latency_ms = self.simulator_latency_ms.saturating_add(resp.latency_ms);
        Ok(resp.body.text("/choices/0/message/content").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[tokio::test]
    async fn unsent_user_call_releases_the_hold_before_local_fallback() {
        let llm = LlmBackend::new(crate::spec::LlmSpec::Anthropic {
            base_url: "http://127.0.0.1:1".into(),
            api_key_env: format!("ABSENT_{}", uuid::Uuid::new_v4()),
        });
        let spent = AtomicU64::new(9);
        let mut user = DynamicSimUser::new(
            serde_json::from_value(json!({
                "name":"reader","goal":"check","opening_message":"when?","max_turns":3,"use_llm_driver":true
            }))
            .unwrap(),
        );
        let result = user.next_turn_budgeted(0, "hi", &[], &llm, Some((&spent, 100)), None).await;
        assert!(result.unwrap().is_some());
        assert_eq!(spent.load(Ordering::SeqCst), 9);
    }
}
