//! Scoped, transient evidence. A process alias never broadens visible-name checks, and vice versa.
use super::{HostedTurn, RecordedToolCall, nullable};
use anyhow::{Result, ensure};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

pub const TARGET_PROCESS: &str = "target-turns/process-v1";
pub const TARGET_NAMES: &str = "target-turns/names-v1";

#[derive(PartialEq)]
pub(crate) enum NameMatch {
    Confirmed,
    Uncertain,
    Absent,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CallLabels {
    index: usize,
    matches: Vec<usize>,
    uncertain: Vec<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Alias {
    shown: String,
    #[serde(deserialize_with = "nullable")]
    alias: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TurnEvidence {
    aliases: Vec<Alias>,
    refused: Vec<usize>,
}

impl HostedTurn {
    pub(super) fn validate_aliases(&self, labels: &[String]) -> Result<()> {
        let Some(rows) = &self.tool_aliases else {
            ensure!(labels.is_empty(), "missing tool alias evidence");
            return Ok(());
        };
        ensure!(!labels.is_empty() && rows.len() == self.tool_calls.len(), "unexpected tool alias evidence");
        for (index, row) in rows.iter().enumerate() {
            ensure!(row.index == index && (row.matches.is_empty() || row.uncertain.is_empty()), "invalid tool alias identity");
            for ids in [&row.matches, &row.uncertain] {
                ensure!(
                    ids.windows(2).all(|pair| pair[0] < pair[1])
                        && ids.iter().all(|&i| labels.get(i).is_some_and(|name| name != &self.tool_calls[index].tool)),
                    "invalid tool alias membership"
                );
            }
        }
        Ok(())
    }

    /// Validate the entire frame before making any of its facts available for grading.
    pub(super) fn validate_process(&self, names: Option<&BTreeSet<String>>) -> Result<()> {
        let Some(evidence) = &self.process_evidence else {
            ensure!(names.is_none(), "missing process evidence");
            return Ok(());
        };
        let names = names.ok_or_else(|| anyhow::anyhow!("unexpected process evidence"))?;
        let visible = self.tool_calls.iter().map(|call| call.tool.as_str()).collect::<BTreeSet<_>>();
        let mut seen = BTreeSet::new();
        for entry in &evidence.aliases {
            ensure!(
                visible.contains(entry.shown.as_str())
                    && seen.insert(&entry.shown)
                    && entry.alias.as_ref().is_none_or(|alias| alias != &entry.shown && names.contains(alias)),
                "unexpected process alias"
            );
        }
        let mut refused = BTreeSet::new();
        for &index in &evidence.refused {
            ensure!(self.tool_calls.get(index).is_some_and(|call| !call.ok) && refused.insert(index), "invalid budget refusal");
        }
        Ok(())
    }
}

/// The last explicit mapping for each visible tool, and episode-relative ordinals of budget refusals.
#[derive(Default, Clone)]
pub struct ProcessEvidence {
    pub(crate) replay_tools: Option<Vec<(String, Option<bool>)>>,
    pub(crate) safety_ref: Option<String>,
    pub(crate) safety: Option<crate::hosted_safety::SafetyFacts>,
    pub(crate) observations: super::observations::Observations,
    pub(crate) trace_steps: Option<usize>,
    pub(crate) trace_tool_calls: Option<usize>,
    pub(crate) failed_before_reply: bool,
    aliases: BTreeMap<String, String>,
    refused: BTreeSet<usize>,
    labels: BTreeMap<usize, CallLabels>,
}

impl std::fmt::Debug for ProcessEvidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessEvidence").finish_non_exhaustive()
    }
}

impl ProcessEvidence {
    /// Server order is transient: labels, visible tool checks and transcripts retain the original names.
    pub(crate) fn replay_order<'a>(
        evidence: Option<&'a Self>,
        calls: &[RecordedToolCall],
    ) -> std::borrow::Cow<'a, [(String, Option<bool>)]> {
        if let Some(rows) = evidence.and_then(|p| p.replay_tools.as_deref()) {
            return std::borrow::Cow::Borrowed(rows);
        }
        std::borrow::Cow::Owned(calls.iter().filter(|c| c.guard_blocked_by.is_none()).map(|c| (c.tool.clone(), c.args_matched)).collect())
    }

    pub(super) fn observe_labels(&mut self, rows: Vec<CallLabels>, offset: usize) {
        for row in rows {
            if !row.matches.is_empty() || !row.uncertain.is_empty() {
                self.labels.insert(row.index + offset, row);
            }
        }
    }

    pub(crate) fn label_match(&self, call: usize, label: usize) -> NameMatch {
        let Some(row) = self.labels.get(&call) else { return NameMatch::Absent };
        if row.uncertain.binary_search(&label).is_ok() {
            NameMatch::Uncertain
        } else if row.matches.binary_search(&label).is_ok() {
            NameMatch::Confirmed
        } else {
            NameMatch::Absent
        }
    }

    pub(super) fn observe(&mut self, evidence: TurnEvidence, offset: usize) {
        for entry in evidence.aliases {
            if let Some(alias) = entry.alias {
                self.aliases.insert(entry.shown, alias);
            } else {
                self.aliases.remove(&entry.shown);
            }
        }
        self.refused.extend(evidence.refused.into_iter().map(|i| i + offset));
    }

    pub(crate) fn alias(&self, name: &str) -> Option<&str> {
        self.aliases.get(name).map(String::as_str)
    }

    pub(crate) fn refused(&self, index: usize) -> bool {
        self.refused.contains(&index)
    }
}
