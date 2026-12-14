use super::{FrozenGrading, Rule};
use crate::hosted_turn::observations::Scope;
use anyhow::{Result, ensure};
use std::collections::BTreeSet;

impl FrozenGrading {
    pub(crate) fn observation_scope(&self, replay: bool) -> Option<Scope> {
        self.observations?;
        let mut scope = Scope { reply: replay, ..Default::default() };
        for check in &self.checks {
            match &check.rule {
                Rule::ValidJson | Rule::Contains { .. } | Rule::Regex { .. } | Rule::ReplyLength { .. } => scope.reply = true,
                Rule::Latency { .. } => scope.latency = true,
                Rule::TraceCost { .. } => scope.cost = true,
                Rule::NoError => scope.outcome.errored = true,
                Rule::Completed => scope.outcome.completed = true,
                Rule::StepOrder { slots } => {
                    if let Some(max) = slots.iter().max() {
                        scope.slots = scope.slots.max(usize::from(*max) + 1);
                    }
                }
                _ => {}
            }
        }
        Some(scope)
    }

    pub(super) fn validate_observations(&self, bound: bool, replay: bool) -> Result<()> {
        let scope = self.observation_scope(replay);
        ensure!(scope.as_ref().is_none_or(|s| bound && s.required()), "observations require a bound check");
        let mut slots = BTreeSet::new();
        let mut terms = 0usize;
        for check in &self.checks {
            match &check.rule {
                Rule::ReplyLength { minimum, maximum } => {
                    ensure!(
                        minimum.is_none_or(|n| n <= 9_007_199_254_740_991) && maximum.is_none_or(|n| n <= 9_007_199_254_740_991),
                        "invalid length limit"
                    );
                }
                Rule::Latency { max_ms } => ensure!((1..=9_007_199_254_740_991).contains(max_ms), "invalid latency limit"),
                Rule::TraceCost { max_usd } => ensure!(max_usd.1 > 0.0, "invalid trace cost limit"),
                Rule::Completed | Rule::NoError => {}
                Rule::StepOrder { slots: row } => {
                    terms = terms.saturating_add(row.len());
                    ensure!(!row.is_empty() && terms <= 4096 && row.iter().all(|slot| *slot < 1024), "invalid trace step slots");
                    slots.extend(row.iter().copied());
                }
                _ => continue,
            }
            ensure!(scope.is_some(), "the check requires observations");
        }
        ensure!(scope.is_none_or(|s| slots.len() == s.slots), "unused trace step slots");
        Ok(())
    }
}
