//! A fresh subset of a frozen grid. The host retains prior results; they never enter this execution.
use crate::spec::{RunSpec, SearchStrategy, budget_microusd};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

pub const CELL_SELECTION: &str = "cell-selection/v1";
pub const CELL_DEFER: &str = "cell-selection/defer-v1";

// Omission is the legacy contract. Explicit null is never a negotiated order.
fn deferred_offsets<'de, D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Option<Vec<usize>>, D::Error> {
    Vec::deserialize(deserializer).map(Some)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CellSelection {
    /// Strictly increasing offsets in trial → scenario → variant order.
    pub indices: Vec<usize>,
    pub digest: String,
    /// Selected offsets to schedule last within their own (trial, scenario) pair.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deferred_offsets")]
    pub deferred: Option<Vec<usize>>,
}

impl CellSelection {
    /// Bind the ordered axes as well as the positions. An old mask must not silently select different work.
    pub fn digest_for(spec: &RunSpec, run_id: &str, attempt: &str, contract: &str, indices: &[usize]) -> Result<String> {
        let variants: Vec<_> = spec.variants.iter().map(|v| v.id.as_str()).collect();
        let scenarios: Vec<_> = spec.scenarios.iter().map(|s| s.id.as_str()).collect();
        let bytes = serde_json::to_vec(&(CELL_SELECTION, run_id, attempt, contract, spec.trials, variants, scenarios, indices))?;
        Ok(hex::encode(Sha256::digest(bytes)))
    }

    pub fn deferred_digest(selection_digest: &str, deferred: &[usize]) -> Result<String> {
        let bytes = serde_json::to_vec(&(CELL_DEFER, selection_digest, deferred))?;
        Ok(hex::encode(Sha256::digest(bytes)))
    }

    pub fn verify(&self, spec: &RunSpec, run_id: &str, attempt: &str, contract: &str) -> Result<()> {
        self.validate_grid(spec)?;
        let base = Self::digest_for(spec, run_id, attempt, contract, &self.indices)?;
        let expected = match &self.deferred {
            None => base,
            Some(indices) => Self::deferred_digest(&base, indices)?,
        };
        ensure!(self.digest == expected, "cell selection digest mismatch");
        Ok(())
    }

    fn validate_grid(&self, spec: &RunSpec) -> Result<()> {
        ensure!(
            spec.strategy == SearchStrategy::Full
                && spec.decision.is_none()
                && !spec.shared_entity_guards
                && spec.max_scenarios.is_none()
                && spec.trace_seeds_file.is_none()
                && spec.variants.iter().all(|v| v.guards_file.is_none() && v.mutation.wire_hook.is_none())
                && (spec.target.is_native() || spec.target.is_hosted_turn())
                && budget_microusd(spec.budget_usd) > 0,
            "cell selection requires an independent, materialized grid with remaining budget"
        );
        let size =
            spec.variants.len().checked_mul(spec.scenarios.len()).and_then(|n| n.checked_mul(spec.trials)).context("grid size overflow")?;
        ensure!(
            self.indices.last().is_some_and(|i| *i < size) && self.indices.windows(2).all(|pair| pair[0] < pair[1]),
            "cell indices must be nonempty, strictly increasing and in range"
        );
        if let Some(deferred) = &self.deferred {
            ensure!(
                !deferred.is_empty() && deferred.windows(2).all(|p| p[0] < p[1]),
                "deferred offsets must be nonempty and strictly increasing"
            );
            let width = spec.variants.len();
            for offsets in deferred.chunk_by(|a, b| a / width == b / width) {
                let group = offsets[0] / width;
                let first = self.indices.partition_point(|i| i / width < group);
                let end = self.indices.partition_point(|i| i / width <= group);
                let siblings = &self.indices[first..end];
                ensure!(
                    offsets.len() < siblings.len() && offsets.iter().all(|i| siblings.binary_search(i).is_ok()),
                    "deferred offsets require selected companions"
                );
            }
        }
        let mut names = HashSet::new();
        ensure!(spec.variants.iter().all(|v| !v.id.trim().is_empty() && names.insert(v.id.as_str())), "invalid variant axis");
        names.clear();
        ensure!(spec.scenarios.iter().all(|s| !s.id.trim().is_empty() && names.insert(s.id.as_str())), "invalid scenario axis");
        Ok(())
    }

    pub(crate) fn coordinates(&self, spec: &RunSpec) -> Result<impl Iterator<Item = (usize, usize, usize)> + '_> {
        self.validate_grid(spec)?;
        let variants = spec.variants.len();
        let scenarios = spec.scenarios.len();
        Ok(self.indices.iter().map(move |&i| (i / variants / scenarios, i / variants % scenarios, i % variants)))
    }
}
