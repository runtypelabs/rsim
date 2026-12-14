//! A state read is scoped to one finished episode. The host evaluates its own
//! frozen conditions; no query, tool name, row, field value or grant crosses
//! into the local grader.

use crate::hosted_turn::HostedTurnBinding;
use crate::spec::RunSpec;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

pub const TARGET_STATE: &str = "target-turns/state-v1";

#[must_use]
pub fn required(spec: &RunSpec) -> bool {
    spec.scenarios.iter().any(|sc| sc.frozen_grading.as_ref().is_some_and(|g| !g.state_check_ids().is_empty()))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StateRequest<'a> {
    pub run_id: &'a str,
    pub(crate) variant_id: &'a str,
    pub(crate) scenario_id: &'a str,
    pub(crate) trial_index: usize,
    pub(crate) episode_id: &'a str,
}

debug_fields!(StateRequest<'_>, trial_index);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    id: String,
    pub(crate) passed: bool,
    pub(crate) count: u64,
}

debug_fields!(Check, passed, count);

pub enum StateEvidence {
    Observed(BTreeMap<String, Check>),
    MockedWrite,
    ReadFailed,
}

impl std::fmt::Debug for StateEvidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Observed(..) => f.write_str("Observed(..)"),
            Self::MockedWrite => f.write_str("MockedWrite"),
            Self::ReadFailed => f.write_str("ReadFailed"),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    #[default]
    #[serde(skip_deserializing)]
    Complete,
    MockedWrite,
    ReadFailed,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StateReceipt {
    run_id: String,
    variant_id: String,
    scenario_id: String,
    trial_index: usize,
    episode_id: String,
    checks: Vec<Check>,
    #[serde(default)]
    unavailable: Status,
}

debug_fields!(StateReceipt, trial_index);

impl StateReceipt {
    pub fn validate_status(&self, status: u16) -> Result<()> {
        ensure!(
            matches!((&self.unavailable, status), (Status::Complete, 200) | (Status::MockedWrite, 422) | (Status::ReadFailed, 502)),
            "state response status mismatch"
        );
        Ok(())
    }
}

impl StateRequest<'_> {
    pub(crate) async fn read(&self, (binding, timeout): (&dyn HostedTurnBinding, Duration), expected: &[&str]) -> Result<StateEvidence> {
        let receipt =
            tokio::time::timeout(timeout, binding.read_state(self)).await.map_err(|_| anyhow::anyhow!("hosted state timed out"))??;
        ensure!(
            receipt.run_id == self.run_id
                && receipt.variant_id == self.variant_id
                && receipt.scenario_id == self.scenario_id
                && receipt.trial_index == self.trial_index
                && receipt.episode_id == self.episode_id,
            "state receipt identity mismatch"
        );
        if !matches!(receipt.unavailable, Status::Complete) {
            ensure!(receipt.checks.is_empty(), "unexpected results for unavailable state");
            return Ok(match receipt.unavailable {
                Status::MockedWrite => StateEvidence::MockedWrite,
                Status::ReadFailed => StateEvidence::ReadFailed,
                Status::Complete => unreachable!(),
            });
        }
        ensure!(receipt.checks.len() == expected.len(), "state receipt length mismatch");
        let mut result = BTreeMap::new();
        for check in receipt.checks {
            ensure!(check.count < (1_u64 << 53) && result.insert(check.id.clone(), check).is_none(), "invalid state receipt");
        }
        ensure!(expected.iter().all(|id| result.contains_key(*id)), "state check identity mismatch");
        Ok(StateEvidence::Observed(result))
    }
}
