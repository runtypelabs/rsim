//! Scope observations to the checks in one policy. These are transient evidence, not report fields.
use super::{HostedEpisode, HostedTurn, ProcessEvidence, nullable};
use anyhow::{Result, ensure};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

pub const TARGET_OBSERVATIONS: &str = "target-turns/observations-v1";

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Profile {
    V1,
}

#[derive(Default)]
pub(crate) struct OutcomeScope {
    pub errored: bool,
    pub completed: bool,
}

#[derive(Default)]
pub(crate) struct Scope {
    pub reply: bool,
    pub latency: bool,
    pub cost: bool,
    pub outcome: OutcomeScope,
    pub slots: usize,
}

impl Scope {
    pub(crate) fn required(&self) -> bool {
        self.reply || self.latency || self.cost || self.outcome.errored || self.outcome.completed || self.slots > 0
    }
}

pub(crate) fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// Preserve the sender's binary64 number exactly even at a comparison boundary.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub(crate) struct Amount(String, pub f64);

impl TryFrom<String> for Amount {
    type Error = &'static str;
    fn try_from(raw: String) -> Result<Self, Self::Error> {
        let invalid = "invalid non-negative amount";
        if raw.len() > 32 || !raw.bytes().all(|c| matches!(c, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')) {
            return Err(invalid);
        }
        let value: f64 = raw.parse().map_err(|_| invalid)?;
        if !value.is_finite() || value.is_sign_negative() {
            return Err(invalid);
        }
        Ok(Self(raw, value))
    }
}

impl From<Amount> for String {
    fn from(amount: Amount) -> String {
        amount.0
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TraceCost {
    #[serde(deserialize_with = "nullable")]
    usd: Option<Amount>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TurnObservations {
    #[serde(default, deserialize_with = "present")]
    reply_from_end: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    latency_ms: Option<Amount>,
    #[serde(default, deserialize_with = "present")]
    trace_cost: Option<TraceCost>,
    #[serde(default, deserialize_with = "present")]
    errored: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    completed: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    step_hits: Option<Vec<Vec<u16>>>,
}

#[derive(Default, Clone, Copy)]
pub(crate) struct ObservedCost {
    pub usd: Option<f64>,
}

#[derive(Default, Clone)]
pub(crate) struct Observations {
    pub reply_from_end: Option<usize>,
    pub latency_ms: Option<f64>,
    pub trace_cost: Option<ObservedCost>,
    pub errored: Option<bool>,
    pub completed: Option<bool>,
    pub step_hits: Option<Vec<Vec<u16>>>,
}

fn trimmed(value: &str) -> &str {
    // ECMAScript WhiteSpace and LineTerminator differ from Unicode White_Space in these two characters.
    value.trim_matches(|c: char| c == '\u{feff}' || (c != '\u{85}' && c.is_whitespace()))
}

fn replies<'a>(messages: impl Iterator<Item = &'a Value>) -> impl Iterator<Item = &'a str> {
    messages.filter(|m| m["role"] == "assistant").map(|m| m["content"].as_str().unwrap_or_default())
}

pub(crate) fn selected_reply<'a>(messages: &'a [Value], profile: Option<Profile>, process: Option<&ProcessEvidence>) -> &'a str {
    let mut assistants = replies(messages.iter().rev());
    if profile.is_none() {
        return assistants.next().unwrap_or_default();
    }
    match process.and_then(|p| p.observations.reply_from_end) {
        Some(0) => "",
        Some(n) => assistants.nth(n - 1).map_or_default(trimmed),
        // The supported transcript-only subset has no non-text actions.
        None => assistants.map(trimmed).find(|text| !text.is_empty()).unwrap_or_default(),
    }
}

impl HostedTurn {
    pub(super) fn validate_observations(&self, scope: Option<&Scope>, previous: Option<&HostedEpisode>, history: &[Value]) -> Result<()> {
        let Some(observed) = self.observations.as_ref() else {
            ensure!(scope.is_none(), "missing turn observations");
            return Ok(());
        };
        let scope = scope.ok_or_else(|| anyhow::anyhow!("unexpected turn observations"))?;
        ensure!(
            observed.reply_from_end.is_some() == scope.reply
                && observed.latency_ms.is_some() == scope.latency
                && observed.trace_cost.is_some() == scope.cost
                && observed.errored.is_some() == scope.outcome.errored
                && observed.completed.is_some() == scope.outcome.completed
                && observed.step_hits.is_some() == (scope.slots > 0),
            "turn observation scope mismatch"
        );
        if let Some(n) = observed.reply_from_end {
            let mut choices = replies(self.messages.iter().rev().chain(history.iter().rev())).map(trimmed);
            let valid = if n == 0 {
                // A blank action-bearing message ends text selection even if earlier text exists.
                choices.next().is_none_or(str::is_empty)
            } else {
                choices.position(|s| !s.is_empty()) == Some(n - 1)
            };
            ensure!(valid, "invalid final reply selection");
        }
        let prior = previous.and_then(|p| p.process.as_ref()).map(|p| &p.observations);
        if let Some(hits) = &observed.step_hits {
            let count = prior.and_then(|p| p.step_hits.as_ref()).map_or(0, Vec::len);
            ensure!(
                hits.len().saturating_add(count) <= 100_000
                    && self.grading_evidence.as_ref().is_none_or(|e| hits.len() <= e.trace_steps)
                    && hits.iter().all(|row| (1..=3).contains(&row.len())
                        && row.windows(2).all(|pair| pair[0] < pair[1])
                        && row.iter().all(|slot| usize::from(*slot) < scope.slots)),
                "invalid trace step observations"
            );
        }
        if let Some(amount) = &observed.latency_ms {
            ensure!((prior.and_then(|p| p.latency_ms).unwrap_or_default() + amount.1).is_finite(), "invalid latency sum");
        }
        if let Some(amount) = observed.trace_cost.as_ref().and_then(|cost| cost.usd.as_ref()) {
            ensure!(
                (prior.and_then(|p| p.trace_cost.and_then(|cost| cost.usd)).unwrap_or_default() + amount.1).is_finite(),
                "invalid trace cost sum"
            );
        }
        Ok(())
    }
}

impl Observations {
    pub(super) fn observe(&mut self, turn: TurnObservations) {
        self.reply_from_end = turn.reply_from_end;
        self.completed = turn.completed;
        self.errored = turn.errored;
        if let Some(hits) = turn.step_hits {
            self.step_hits.get_or_insert_with(Vec::new).extend(hits);
        }
        if let Some(latency) = turn.latency_ms {
            *self.latency_ms.get_or_insert(0.0) += latency.1;
        }
        if let Some(cost) = turn.trace_cost {
            let total = &mut self.trace_cost.get_or_insert_default().usd;
            if let Some(amount) = cost.usd {
                *total.get_or_insert(0.0) += amount.1;
            }
        }
    }
}
