//! Thin wrapper re-evaluating a frozen local run against explicitly supplied checks via `grader::grade_episode_with_services`.
//! No target or SQLite world is started; the frozen pack is strictly data.

mod frozen;
mod score;

use crate::decision::{DecisionEngine, DecisionProviderSpec};
use crate::evidence::failed_critical;
use crate::grader::{GradeResult, GradeStatus};
use crate::judge::JudgeEngine;
use crate::llm::ModelPricing;
use crate::pack::SimPack;
use crate::spec::{Assertion, LlmSpec, budget_microusd};
use anyhow::{Context, Result, ensure};
use futures::{StreamExt, TryStreamExt, stream};
use score::CheckCounts;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

pub(crate) fn validate_repair_checks(checks: &[Assertion]) -> Result<()> {
    score::validate_checks(checks).map(drop)
}

const VERSION: &str = "rsim-regrade/v1";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Checks {
    #[serde(alias = "validators")]
    assertions: Vec<Assertion>,
    judge_llm: Option<LlmSpec>,
    judge_model: Option<String>,
    decision_llm: Option<DecisionProviderSpec>,
    decision_model: Option<String>,
    #[serde(default)]
    model_pricing: BTreeMap<String, ModelPricing>,
}

#[derive(Serialize)]
pub struct Preview {
    pub source_digest: String,
    pub checks_digest: String,
    pub episodes: usize,
    pub judge_checks: usize,
    pub external_checks: usize,
    pub budget_usd: f64,
    pub concurrency: usize,
    pub simulated_judge: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unpriced_decision_models: Vec<String>,
}

debug_fields!(Preview, episodes, judge_checks, external_checks, concurrency, simulated_judge);

#[derive(Deserialize, Serialize, Clone, Copy, Debug)]
pub struct Verdict {
    pub status: GradeStatus,
    pub passed: bool,
    pub score: f64,
    pub critical_failed: bool,
}

impl Verdict {
    fn differs_from(&self, prior: &Self) -> bool {
        self.status != prior.status
            || self.passed != prior.passed
            || self.critical_failed != prior.critical_failed
            || (self.score - prior.score).abs() > 4.0 * f64::EPSILON
    }
}

fn safe_failure(grade: &GradeResult) -> Option<String> {
    if grade.status == GradeStatus::Graded {
        return None;
    }
    let message = if grade.assertions.iter().any(|a| a.error.is_some() && a.has_failed_label_prefix("exec(")) {
        "External check failed to produce a result. Check the command and its JSON response."
    } else if grade.scoring_error.as_deref().is_some_and(|s| s.starts_with("scoring_failed: run budget exhausted")) {
        "Judge budget exhausted. Reduce concurrency or raise the budget."
    } else if grade.scoring_error.as_deref().is_some_and(|s| s.contains("no pricing for decision model")) {
        "Missing pricing for the decision model. Add [model_pricing] to the checks file or pass --pricing-file."
    } else {
        "Scoring failed. Check the judge settings and response format."
    };
    Some(message.to_owned())
}

impl From<&GradeResult> for Verdict {
    fn from(g: &GradeResult) -> Self {
        Self { status: g.status, passed: g.passed, score: g.score, critical_failed: failed_critical(&g.assertions) }
    }
}

#[derive(Deserialize, Serialize)]
pub struct Row {
    pub episode_id: String,
    pub variant_id: String,
    pub scenario_id: String,
    pub trial: usize,
    pub before: Verdict,
    #[serde(flatten)]
    pub verdict: Verdict,
    pub changed: bool,
    pub judge_cost_usd: f64,
    pub judge_input_tokens: u64,
    pub judge_output_tokens: u64,
    pub failed_checks: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scoring_error: Option<String>,
}

debug_fields!(Row, trial, changed, judge_input_tokens, judge_output_tokens);

#[derive(Deserialize, Serialize)]
pub struct Receipt {
    pub version: String,
    pub source_digest: String,
    pub checks_digest: String,
    pub against_checks_digest: Option<String>,
    pub episodes: usize,
    pub changed: usize,
    pub failed: usize,
    pub scoring_failed: usize,
    pub simulated_judge: bool,
    pub judge_model: Option<String>,
    pub judge_cache_hits: usize,
    pub judge_cache_misses: usize,
    pub judge_cost_usd: f64,
    pub rows: Vec<Row>,
}

debug_fields!(Receipt, episodes, changed, failed, scoring_failed, simulated_judge);

pub struct Request<'a> {
    pub run_dir: &'a Path,
    pub checks: &'a Path,
    pub against: Option<&'a Path>,
    pub variants: &'a [String],
    pub scenarios: &'a [String],
    pub budget_usd: f64,
    pub concurrency: usize,
    pub use_cache: bool,
    pub pricing_overrides: BTreeMap<String, ModelPricing>,
    pub catalog_pricing: BTreeMap<String, ModelPricing>,
}

debug_fields!(Request<'_>, concurrency, use_cache);

pub struct Prepared<'a> {
    pub preview: Preview,
    request: Request<'a>,
    checks: Checks,
    counts: CheckCounts,
    packs: Vec<SimPack>,
    prior: Option<Receipt>,
}

debug_fields!(Prepared<'_>);

fn source_digest(packs: &[SimPack]) -> Result<String> {
    let mut hash = Sha256::new();
    for pack in packs {
        let e = &pack.episode;
        serde_json::to_writer(
            &mut hash,
            &(
                &e.run_id,
                &e.episode_id,
                &e.variant_id,
                &e.scenario_id,
                e.trial,
                &pack.scenario.name,
                &pack.scenario.goal,
                &e.final_messages,
                &e.tool_calls,
                &e.final_world_tables,
                e.turns.len(),
                e.target_cost_usd,
            ),
        )?;
    }
    Ok(hex::encode(hash.finalize()))
}

fn read_prior(path: &Path, source: &str, packs: &[SimPack]) -> Result<Receipt> {
    let receipt: Receipt =
        serde_json::from_reader(std::io::BufReader::new(fs::File::open(path)?)).context("expected a regrade receipt for --against")?;
    ensure!(
        receipt.version == VERSION
            && receipt.source_digest == source
            && receipt.episodes == packs.len()
            && receipt.rows.len() == packs.len(),
        "--against must refer to the same frozen run and selected episodes"
    );
    for (row, pack) in receipt.rows.iter().zip(packs) {
        let e = &pack.episode;
        ensure!(
            row.episode_id == e.episode_id && row.variant_id == e.variant_id && row.scenario_id == e.scenario_id && row.trial == e.trial,
            "mismatched episode in --against receipt"
        );
    }
    Ok(receipt)
}

pub fn prepare(request: Request<'_>) -> Result<Prepared<'_>> {
    ensure!(request.concurrency > 0, "--concurrency must be positive");
    ensure!(
        request.budget_usd.is_finite() && request.budget_usd > 0.0 && budget_microusd(request.budget_usd) > 0,
        "--budget must be positive and at least one microdollar"
    );
    let contents = fs::read_to_string(request.checks).context("cannot read --checks file")?;
    let checks: Checks = if request.checks.extension().is_some_and(|x| x == "json") {
        serde_json::from_str(&contents).context("invalid JSON checks")?
    } else {
        toml::from_str(&contents).map_err(|e: toml::de::Error| anyhow::anyhow!("invalid TOML checks: {}", e.message()))?
    };
    let counts = score::validate_checks(&checks.assertions)?;
    ensure!(
        counts.llm_rubrics == 0
            || (checks.judge_llm.is_some() && checks.judge_model.as_ref().is_some_and(|model| !model.trim().is_empty())),
        "llm_rubric requires explicit judge_llm and judge_model in the checks file"
    );
    ensure!(
        counts.decisions_without_provider == 0 || checks.decision_llm.is_some(),
        "decision checks require explicit decision_llm (or per-check provider) in the checks file"
    );
    let packs = frozen::load(request.run_dir, request.variants, request.scenarios)?;
    ensure!(!packs.is_empty(), "no episodes selected");
    ensure!(
        !counts.needs_target_cost || packs.iter().all(|p| p.episode.target_cost_usd.is_some_and(|c| c.is_finite() && c >= 0.0)),
        "external and cost checks require the saved target cost for each episode"
    );
    let source_digest = source_digest(&packs)?;
    let prior = request.against.map(|path| read_prior(path, &source_digest, &packs)).transpose()?;
    let model_checks = counts.llm_rubrics + counts.decisions;
    let simulated_judge = (counts.llm_rubrics > 0 && matches!(checks.judge_llm, Some(LlmSpec::Mock { .. })))
        || score::uses_mock_decision(&checks.assertions, checks.decision_llm.as_ref());
    let mut merged_pricing = request.pricing_overrides.clone();
    merged_pricing.extend(checks.model_pricing.clone());
    let unpriced_decision_models = score::unpriced_decision_models(
        &checks.assertions,
        checks.decision_llm.as_ref(),
        checks.decision_model.as_deref(),
        &merged_pricing,
        &request.catalog_pricing,
    );
    let preview = Preview {
        source_digest,
        checks_digest: hex::encode(Sha256::digest(serde_json::to_vec(&checks)?)),
        episodes: packs.len(),
        judge_checks: model_checks * packs.len(),
        external_checks: counts.external * packs.len(),
        budget_usd: request.budget_usd,
        concurrency: request.concurrency.min(packs.len()),
        simulated_judge,
        unpriced_decision_models,
    };
    Ok(Prepared { preview, request, checks, counts, packs, prior })
}

impl Prepared<'_> {
    pub async fn execute(self) -> Result<Receipt> {
        let Self { request, checks, counts, packs, preview, prior } = self;
        let cache = request.use_cache && preview.judge_checks > 0;
        let scratch = (!cache).then(tempfile::tempdir).transpose()?;
        let base = request.run_dir.join("regrade-cache");
        let dir = scratch.as_ref().map_or(base.as_path(), |t| t.path());
        for path in [dir.to_owned(), dir.join("judge-cache"), dir.join("decision-cache")] {
            if path.try_exists()? || path.is_symlink() {
                ensure!(path.symlink_metadata()?.is_dir(), "expected an ordinary directory for the regrade cache");
            } else {
                fs::create_dir(path)?;
            }
        }
        let mut model_pricing = request.pricing_overrides;
        model_pricing.extend(checks.model_pricing);
        let judge = match &checks.judge_llm {
            Some(provider) if counts.llm_rubrics > 0 => JudgeEngine::for_run(
                dir,
                provider,
                Some(provider),
                checks.judge_model.as_deref(),
                None,
                &model_pricing,
                &request.catalog_pricing,
                Duration::from_secs(60),
            )?,
            _ => JudgeEngine::open(dir),
        };
        let decision = (counts.decisions > 0).then(|| {
            DecisionEngine::for_run(
                dir,
                &LlmSpec::default(),
                checks.decision_llm.clone(),
                checks.decision_model.clone(),
                model_pricing,
                request.catalog_pricing,
                Duration::from_secs(60),
            )
        });
        let spent = AtomicU64::new(0);
        let budget = (&spent, budget_microusd(request.budget_usd));
        let evaluate = |(idx, pack): (usize, SimPack)| {
            let before = prior.as_ref().map_or_else(|| Verdict::from(&pack.episode.grade), |r| r.rows[idx].verdict);
            let judge = &judge;
            let decision = decision.as_ref();
            let assertions = &checks.assertions;
            async move {
                let (grade, usage) = score::score(&pack, assertions, counts, judge, decision, cache, budget).await?;
                let verdict = Verdict::from(&grade);
                let e = pack.episode;
                Ok::<_, anyhow::Error>(Row {
                    episode_id: e.episode_id,
                    variant_id: e.variant_id,
                    scenario_id: e.scenario_id,
                    trial: e.trial,
                    before,
                    verdict,
                    changed: verdict.differs_from(&before),
                    judge_cost_usd: usage.cost_usd,
                    judge_input_tokens: usage.input_tokens,
                    judge_output_tokens: usage.output_tokens,
                    scoring_error: safe_failure(&grade),
                    failed_checks: grade.assertions.into_iter().filter(|a| !a.passed).map(|a| a.failure_path()).collect(),
                })
            }
        };
        let rows: Vec<Row> = stream::iter(packs.into_iter().enumerate()).map(evaluate).buffered(preview.concurrency).try_collect().await?;
        let (j_hits, j_misses) = judge.stats();
        let (d_hits, d_misses) = decision.as_ref().map_or((0, 0), DecisionEngine::stats);
        Ok(Receipt {
            version: VERSION.to_owned(),
            source_digest: preview.source_digest,
            checks_digest: preview.checks_digest,
            against_checks_digest: prior.map(|r| r.checks_digest),
            episodes: rows.len(),
            changed: rows.iter().filter(|r| r.changed).count(),
            failed: rows.iter().filter(|r| r.verdict.status == GradeStatus::Graded && !r.verdict.passed).count(),
            scoring_failed: rows.iter().filter(|r| r.verdict.status != GradeStatus::Graded).count(),
            simulated_judge: preview.simulated_judge,
            judge_model: checks.judge_model.or(checks.decision_model),
            judge_cache_hits: j_hits + d_hits,
            judge_cache_misses: j_misses + d_misses,
            judge_cost_usd: rows.iter().map(|r| r.judge_cost_usd).sum(),
            rows,
        })
    }
}

pub fn receipt_destination(run: &Path, out: &Path) -> Result<tempfile::NamedTempFile> {
    let path = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")).canonicalize()?;
    ensure!(!path.starts_with(run.canonicalize()?), "choose a receipt outside the saved run directory");
    ensure!(
        !out.try_exists()? && !out.is_symlink() && out.file_name().is_some(),
        "choose a new receipt path; --out never overwrites a file"
    );
    Ok(tempfile::NamedTempFile::new_in(path)?)
}
