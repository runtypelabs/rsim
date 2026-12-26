use rsim_core::evidence::ReleaseStatus;
use rsim_core::grader::GradeStatus;
use rsim_core::pack::EpisodeRecord;
use rsim_core::scheduler::{RunDelivery, RunEvent, RunObserver, RunReport};
use rsim_core::spec::RunSpec;
use serde::Serialize;
use std::io::Write;
use std::path::Path;

const FORMAT: &str = "rsim.run-events/v1";

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum EpisodeOutcome {
    Passed,
    Failed,
    Ungraded,
    NotComparable,
    Error,
}

impl From<&EpisodeRecord> for EpisodeOutcome {
    fn from(record: &EpisodeRecord) -> Self {
        match record.grade.status {
            _ if record.error.is_some() => Self::Error,
            GradeStatus::ScoringFailed => Self::Error,
            GradeStatus::Graded if record.grade.passed => Self::Passed,
            GradeStatus::Graded => Self::Failed,
            GradeStatus::Ungraded => Self::Ungraded,
            GradeStatus::NotComparable => Self::NotComparable,
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Line<'a> {
    RunStarted {
        format: &'a str,
        spec_name: &'a str,
        planned_episodes: usize,
        variants: usize,
        scenarios: usize,
        trials: usize,
    },
    EpisodeCompleted {
        episode_id: &'a str,
        variant_id: &'a str,
        scenario_id: &'a str,
        trial: usize,
        outcome: EpisodeOutcome,
        cost_usd: f64,
        completed_episodes: usize,
        planned_episodes: usize,
    },
    VariantPruned {
        variant_id: &'a str,
        reason: &'a str,
    },
    BudgetExhausted {
        spent_usd: f64,
        budget_usd: f64,
    },
    RunCompleted {
        run_id: &'a str,
        exit_code: u8,
        release_status: Option<ReleaseStatus>,
        next_action: Option<&'a str>,
        completed_episodes: usize,
        planned_episodes: usize,
        total_cost_usd: f64,
        report: String,
    },
}

// INVARIANT: a closed reader must not stop a run that is still saving results, so write errors are dropped.
fn emit(line: &Line<'_>) {
    if let Ok(mut bytes) = serde_json::to_vec(line) {
        bytes.push(b'\n');
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(&bytes).and_then(|()| out.flush());
    }
}

pub(crate) fn run_started(spec: &RunSpec) {
    emit(&Line::RunStarted {
        format: FORMAT,
        spec_name: &spec.name,
        planned_episodes: spec.trials * spec.scenarios.len() * spec.variants.len(),
        variants: spec.variants.len(),
        scenarios: spec.scenarios.len(),
        trials: spec.trials,
    });
}

pub(crate) fn observer() -> RunObserver {
    RunObserver {
        on_event: Box::new(|event| {
            match &event {
                RunEvent::EpisodeComplete { record, completed, planned } => emit(&Line::EpisodeCompleted {
                    episode_id: &record.episode_id,
                    variant_id: &record.variant_id,
                    scenario_id: &record.scenario_id,
                    trial: record.trial,
                    outcome: EpisodeOutcome::from(record.as_ref()),
                    cost_usd: record.cost_usd,
                    completed_episodes: *completed,
                    planned_episodes: *planned,
                }),
                RunEvent::VariantPruned { variant_id, reason } => emit(&Line::VariantPruned { variant_id, reason }),
                RunEvent::BudgetExhausted { spent_usd, budget_usd } => {
                    emit(&Line::BudgetExhausted { spent_usd: *spent_usd, budget_usd: *budget_usd });
                }
            }
            Box::pin(std::future::ready(()))
        }),
        delivery: RunDelivery::Report,
        on_episode_progress: None,
    }
}

pub(crate) fn run_completed(report: &RunReport, exit_code: u8, out_dir: &Path) {
    emit(&Line::RunCompleted {
        run_id: &report.run_id,
        exit_code,
        release_status: report.release.as_ref().map(|release| release.status),
        next_action: report.next_step.as_ref().map(|step| step.action.as_str()),
        completed_episodes: report.completed_episodes,
        planned_episodes: report.planned_episodes,
        total_cost_usd: report.total_cost_usd,
        report: out_dir.join("report.json").display().to_string(),
    });
}
