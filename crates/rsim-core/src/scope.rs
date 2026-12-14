use crate::trace_replay::TraceSeedSpec;
use crate::wire::canonical_json_string;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use sha2::{Digest, Sha256};

pub const NOT_REACHABILITY: &str = "not whether it reaches that state";
pub const STEP_AGREEMENT_RELEASE: &str = "Step agreement cannot approve a release: each action was regenerated from a recorded history, so it shows agreement with the recording, not a correct outcome or a full run";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    EndToEnd,
    RecordedState,
    StepAgreement,
    #[default]
    Unknown,
}

impl Scope {
    #[must_use]
    pub fn words(self) -> &'static str {
        match self {
            Self::EndToEnd => "end to end",
            Self::RecordedState => "recorded state",
            Self::StepAgreement => "step agreement",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    TraceSeed,
    Simpack,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub kind: SourceKind,
    pub id: String,
    pub digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_scope: Option<Scope>,
}

fn digest(domain: &str, parts: &[&[u8]]) -> String {
    let mut hash = Sha256::new();
    hash.update(domain.as_bytes());
    for part in parts {
        hash.update(crate::count_u64(part.len()).to_be_bytes());
        hash.update(part);
    }
    format!("sha256:{}", hex::encode(hash.finalize()))
}

impl Source {
    #[must_use]
    pub fn trace_seed(seed: &TraceSeedSpec) -> Self {
        let content = canonical_json_string(&serde_json::to_value(seed).unwrap_or_default());
        Self {
            kind: SourceKind::TraceSeed,
            parent_scope: None,
            id: seed.id.clone(),
            digest: digest("rsim/trace-seed/v1", &[content.as_bytes()]),
        }
    }

    #[must_use]
    pub fn simpack(episode_id: &str, parent_scope: Scope, messages: &[JsonValue], world: &[u8]) -> Self {
        let history = canonical_json_string(&JsonValue::Array(messages.to_vec()));
        Self {
            kind: SourceKind::Simpack,
            parent_scope: Some(parent_scope),
            id: episode_id.to_string(),
            digest: digest("rsim/simpack-prefix/v1", &[history.as_bytes(), world]),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    pub scope: Scope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    #[serde(default)]
    pub fixed_prefix_turns: usize,
    #[serde(default)]
    pub evaluated_turns: usize,
    #[serde(default)]
    pub recorded_user_turns: usize,
    #[serde(default)]
    pub recorded_tool_answers: usize,
}

pub(crate) struct EpisodeInputs<'a> {
    pub(crate) seed: Option<&'a TraceSeedSpec>,
    pub(crate) restored: Option<Source>,
    pub(crate) fixed_prefix_turns: usize,
    pub(crate) turns: usize,
    pub(crate) recorded_user_turns: usize,
    pub(crate) recorded_tool_answers: usize,
}

impl Provenance {
    pub(crate) fn of_episode(inputs: EpisodeInputs<'_>) -> Self {
        let EpisodeInputs { seed, restored, fixed_prefix_turns, turns, recorded_user_turns, recorded_tool_answers } = inputs;
        let source = restored.filter(|_| fixed_prefix_turns > 0).or_else(|| seed.map(Source::trace_seed));
        Self {
            // INVARIANT: an episode is conditional exactly when a recording fixed part of its history or inputs.
            scope: if source.is_some() { Scope::RecordedState } else { Scope::EndToEnd },
            source,
            fixed_prefix_turns,
            evaluated_turns: turns.saturating_sub(fixed_prefix_turns),
            recorded_user_turns,
            recorded_tool_answers,
        }
    }

    #[must_use]
    pub fn line(&self) -> String {
        let turns = |n: usize| if n == 1 { "1 turn".to_string() } else { format!("{n} turns") };
        let head = format!("scope: {}", self.scope.words());
        match self.scope {
            Scope::RecordedState => format!(
                "{head} │ {} fixed from the recording, {} evaluated │ shows what this version does from that state, {NOT_REACHABILITY}",
                turns(self.fixed_prefix_turns),
                self.evaluated_turns
            ),
            _ => format!("{head} │ {} evaluated", turns(self.evaluated_turns)),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeCounts {
    pub end_to_end: usize,
    pub recorded_state: usize,
    pub unknown: usize,
}

impl ScopeCounts {
    pub fn add(&mut self, scope: Scope) {
        match scope {
            Scope::EndToEnd => self.end_to_end += 1,
            Scope::RecordedState => self.recorded_state += 1,
            Scope::StepAgreement | Scope::Unknown => self.unknown += 1,
        }
    }

    #[must_use]
    pub fn total(&self) -> usize {
        self.end_to_end + self.recorded_state + self.unknown
    }

    #[must_use]
    pub fn all_end_to_end(&self) -> bool {
        self.recorded_state == 0 && self.unknown == 0
    }

    fn conditional_parts(&self, unit: &str) -> Vec<String> {
        let total = self.total();
        let units = if total == 1 { unit.to_string() } else { format!("{unit}s") };
        let mut parts = Vec::new();
        if self.recorded_state > 0 {
            parts.push(format!(
                "{} of {total} {units} started from a recorded state, which shows what a version does from that state, {NOT_REACHABILITY}",
                self.recorded_state
            ));
        }
        if self.unknown > 0 {
            parts.push(format!("{} of {total} {units} had no recorded scope", self.unknown));
        }
        parts
    }

    #[must_use]
    pub fn release_veto(&self) -> Option<String> {
        let parts = self.conditional_parts("pair");
        (!parts.is_empty()).then(|| format!("{}; a release needs end-to-end pairs", parts.join("; ")))
    }

    #[must_use]
    pub fn episodes_line(&self) -> String {
        let total = self.total();
        let mut parts = self.conditional_parts("episode");
        if parts.is_empty() {
            return format!("scope: {total} of {total} {} ran end to end", if total == 1 { "episode" } else { "episodes" });
        }
        if self.end_to_end > 0 {
            parts.push(format!("{} ran end to end", self.end_to_end));
        }
        format!("scope: {}", parts.join("; "))
    }

    #[must_use]
    pub fn pairs_words(&self) -> String {
        [(self.end_to_end, "end to end"), (self.recorded_state, "from a recorded state"), (self.unknown, "of unknown scope")]
            .into_iter()
            .filter(|(n, _)| *n > 0)
            .map(|(n, words)| format!("{n} {words}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn seed(content: &str) -> TraceSeedSpec {
        serde_json::from_value(json!({
            "id": "seed-1",
            "openingMessages": [{"role": "user", "content": content}],
            "toolArgDefaults": {"b": {"x": 1}, "a": {"y": 2}, "c": {"z": 3}}
        }))
        .unwrap()
    }

    fn inputs(seed: Option<&TraceSeedSpec>, restored: Option<Source>, fixed_prefix_turns: usize) -> EpisodeInputs<'_> {
        EpisodeInputs { seed, restored, fixed_prefix_turns, turns: 3, recorded_user_turns: 0, recorded_tool_answers: 0 }
    }

    #[test]
    fn a_seed_source_names_the_recording_without_repeating_it() {
        let source = Source::trace_seed(&seed("card 4111 1111"));
        assert_eq!((source.kind, source.id.as_str()), (SourceKind::TraceSeed, "seed-1"));
        assert!(!serde_json::to_string(&source).unwrap().contains("4111"));
        assert_eq!(source.digest.len(), "sha256:".len() + 64);
        for _ in 0..8 {
            assert_eq!(Source::trace_seed(&seed("card 4111 1111")), source, "the digest depends on map order");
        }
        assert_ne!(Source::trace_seed(&seed("card 4111 1112")).digest, source.digest);
    }

    #[test]
    fn a_restored_prefix_is_identified_by_its_history_and_world() {
        let history = [json!({"role": "user", "content": "hello"})];
        let source = Source::simpack("ep_1", Scope::EndToEnd, &history, b"world");
        assert_eq!(source, Source::simpack("ep_1", Scope::EndToEnd, &history, b"world"));
        assert_ne!(source.digest, Source::simpack("ep_1", Scope::EndToEnd, &history, b"other").digest);
        assert_ne!(source.digest, Source::simpack("ep_1", Scope::EndToEnd, &[], b"world").digest);
    }

    #[test]
    fn only_a_recording_makes_an_episode_conditional() {
        let recorded = seed("hi");
        let pack = || Some(Source::simpack("ep_1", Scope::EndToEnd, &[], b""));

        let fresh = Provenance::of_episode(inputs(None, None, 0));
        assert_eq!((fresh.scope, fresh.source.is_none(), fresh.evaluated_turns), (Scope::EndToEnd, true, 3));

        let own_prefix = Provenance::of_episode(inputs(None, None, 2));
        assert_eq!((own_prefix.scope, own_prefix.fixed_prefix_turns, own_prefix.evaluated_turns), (Scope::EndToEnd, 2, 1));

        let restart = Provenance::of_episode(inputs(None, pack(), 0));
        assert_eq!((restart.scope, restart.source), (Scope::EndToEnd, None));

        let forked = Provenance::of_episode(inputs(Some(&recorded), pack(), 1));
        assert_eq!((forked.scope, forked.source.map(|s| s.kind)), (Scope::RecordedState, Some(SourceKind::Simpack)));

        let replayed = Provenance::of_episode(inputs(Some(&recorded), None, 0));
        assert_eq!((replayed.scope, replayed.source.map(|s| s.kind)), (Scope::RecordedState, Some(SourceKind::TraceSeed)));
    }

    #[test]
    fn only_end_to_end_pairs_leave_a_release_open() {
        let mut counts = ScopeCounts::default();
        counts.add(Scope::EndToEnd);
        assert_eq!((counts.release_veto(), counts.all_end_to_end()), (None, true));
        assert_eq!(counts.episodes_line(), "scope: 1 of 1 episode ran end to end");

        counts.add(Scope::RecordedState);
        counts.add(Scope::Unknown);
        counts.add(Scope::StepAgreement);
        assert_eq!(counts, ScopeCounts { end_to_end: 1, recorded_state: 1, unknown: 2 });
        let veto = counts.release_veto().unwrap();
        assert!(
            veto.contains("1 of 4 pairs started from a recorded state") && veto.contains("2 of 4 pairs had no recorded scope"),
            "{veto}"
        );
        assert!(veto.contains(NOT_REACHABILITY));
        assert_eq!(counts.pairs_words(), "1 end to end, 1 from a recorded state, 2 of unknown scope");
        assert!(counts.episodes_line().ends_with("1 ran end to end"));
    }

    #[test]
    fn the_weakest_side_sets_the_scope_of_a_pair() {
        assert_eq!(Scope::EndToEnd.max(Scope::RecordedState), Scope::RecordedState);
        assert_eq!(Scope::RecordedState.max(Scope::Unknown), Scope::Unknown);
        assert_eq!(Scope::default(), Scope::Unknown);
    }
}
