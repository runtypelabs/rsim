//! `rsim` — deterministic agent simulation, replay, fork, and proxy utility.
//!
//! Exit codes:
//! - `1`: simulation or verification failed (assertion failure, regression, failed critical check, unsafe guard set)
//! - `2`: invalid usage, spec error, or runtime error
//! - `3`: insufficient evidence: the comparison had too little data to meet its decision or show a regression

use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand, ValueEnum};
use rsim_core::comparison::{
    diff_run_dirs, push_decision_lines_with_unused, push_paired_lines, push_sets, push_variant_table, run_release_line,
};
use rsim_core::evidence::{
    Outcome, check_margin, critical_line, evidence_line, failed_critical, missing_line, next_sentence, observed_line, release_line,
};
use rsim_core::grader::GradeStatus;
use rsim_core::guards::{GuardCallRecord, RuntimeGuard, verify_guard_set};
use rsim_core::import_seeds::read_exports;
use rsim_core::intercept::InterceptPlane;
use rsim_core::llm::LlmBackend;
use rsim_core::mutate::{ContextMutation, ToolSurfaceMutation};
use rsim_core::pack::{EpisodeRecord, SimPack, fork_simpack_at_turn};
use rsim_core::pricing::{PricingOptions, PricingSource, resolve_cli_pricing};
use rsim_core::proxy::{ProxyConfig, start_proxy, write_trace_seeds_jsonl};
use rsim_core::scheduler::{RunOptions, RunReport, execute_run};
use rsim_core::spec::{LlmSpec, RunSpec, SearchStrategy, TargetSpec};
use rsim_core::step_replay;
use rsim_core::target::TargetRuntime;
#[cfg(unix)]
use rsim_core::target::kill_tracked_children;
use rsim_core::trace_replay::TraceSeedSpec;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(name = "rsim", version, about = "Deterministic simulation, replay, fork, and wire proxy for AI agents", propagate_version = true)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Clone, Copy, ValueEnum)]
enum CliStrategy {
    Full,
    EarlyStop,
    Halving,
}

#[derive(clap::Args)]
struct PricingArgs {
    #[arg(long, help = "Pricing catalog: auto, models-dev or none")]
    pricing_source: Option<PricingSource>,
    #[arg(long, help = "URL of a JSON model pricing catalog")]
    pricing_url: Option<String>,
    #[arg(long, visible_alias = "model-pricing", help = "TOML or JSON file of per-model price overrides")]
    pricing_file: Option<PathBuf>,
    #[arg(long, help = "Use cached prices and explicit overrides without a network fetch")]
    no_pricing_fetch: bool,
}

impl From<PricingArgs> for PricingOptions {
    fn from(args: PricingArgs) -> Self {
        Self { source: args.pricing_source, url: args.pricing_url, file: args.pricing_file, no_fetch: args.no_pricing_fetch }
    }
}

impl From<CliStrategy> for SearchStrategy {
    fn from(s: CliStrategy) -> Self {
        match s {
            CliStrategy::Full => SearchStrategy::Full,
            CliStrategy::EarlyStop => SearchStrategy::EarlyStop,
            CliStrategy::Halving => SearchStrategy::Halving,
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    #[command(about = "Transparent LLM proxy: record real agent traffic directly into canonical TraceSeed JSONL")]
    Proxy(ProxyArgs),
    /// Convert OpenTelemetry or Runtype JSON trace exports to replay seeds (JSONL).
    Import(ImportArgs),
    /// Check exact next-action drift, not quality. Exit 0 match, 1 drift, 2 error, 3 incomplete coverage.
    StepReplay(StepReplayArgs),
    /// Apply a new set of checks to saved answers without regenerating episodes.
    Regrade(RegradeArgs),
    #[command(about = "Run a simulation spec through the local MITM proxy and isolated SQLite worlds")]
    Run(RunArgs),
    /// Time-travel fork a saved `.simpack.json` at turn `k` with optional message, prompt, model, or guard overrides.
    Fork(ForkArgs),
    #[command(about = "Statically verify a RuntimeGuard rule set for deadlocks, unreachable tools, and shadowing")]
    Guards(GuardsArgs),
    /// Statically compare two saved `rsim run` output directories with paired cluster statistics.
    Diff(DiffArgs),
    /// Render a single-file static HTML report from a saved `rsim run` output directory.
    Report(ReportArgs),
    /// Diagnose a saved `.simpack.json`: per-box context token accounting, KV-cache prefix lint, and optional causal block ablation.
    Diagnose(DiagnoseArgs),
    /// Run Monte Carlo decision-coverage calibration across identical arms, boundary losses, imbalanced clusters, missingness, and adaptive pilots.
    Calibrate(CalibrateArgs),
}

#[derive(clap::Args)]
struct ProxyArgs {
    /// Port to bind (`0` selects an ephemeral localhost port).
    #[arg(long, default_value_t = 8899)]
    port: u16,
    /// OpenAI-compatible upstream base URL.
    #[arg(long, default_value = "https://api.openai.com/v1")]
    upstream: String,
    /// Anthropic upstream base URL.
    #[arg(long, default_value = "https://api.anthropic.com")]
    anthropic_upstream: String,
    #[arg(help = "Output path for recorded TraceSeed JSONL")]
    #[arg(long, default_value = "seeds.jsonl")]
    out: PathBuf,
    #[arg(help = "Optional output path for a starter TOML RunSpec pointing at `--out`")]
    #[arg(long)]
    spec_out: Option<PathBuf>,
    /// Optional spend cap in USD; proxy rejects calls with HTTP 429 once exceeded.
    #[arg(long)]
    budget_usd: Option<f64>,
    #[command(flatten)]
    pricing: PricingArgs,
    /// Emit machine-readable JSON summary to stdout on shutdown.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
struct ImportArgs {
    /// One JSON export per file: OTLP resourceSpans or Runtype root.entry. For live capture use rsim proxy.
    #[arg(required = true)]
    inputs: Vec<PathBuf>,
    #[arg(help = "Output path for canonical TraceSeed JSONL")]
    #[arg(long, default_value = "seeds.jsonl")]
    out: PathBuf,
    /// Write an ungraded mock spec pointing at --out (TOML, or JSON with a .json extension).
    #[arg(long)]
    spec_out: Option<PathBuf>,
    /// Emit JSON summary to stdout.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
struct StepReplayArgs {
    #[arg(help = "Path to a TOML or JSON RunSpec (provides model/LLM config and optional `trace_seeds_file`)")]
    spec: PathBuf,
    #[arg(help = "Optional TraceSeed JSON/JSONL file overriding `spec.trace_seeds_file`")]
    #[arg(long)]
    seeds: Option<PathBuf>,
    /// Model name to evaluate (defaults to the first variant's model in `spec`).
    #[arg(long)]
    model: Option<String>,
    /// Draws per step. Compare the most frequent exact action (earliest on ties); resampling removes pinned seeds.
    #[arg(long, default_value_t = 1)]
    samples: usize,
    /// Resample this model too and compare both to the same recording (requires --samples >= 2).
    #[arg(long)]
    baseline_model: Option<String>,
    #[arg(help = "Request token diagnostics on OpenAI Chat steps and report them for the first candidate draw when available")]
    #[arg(long)]
    logprobs: bool,
    #[arg(
        help = "Non-inferiority loss tolerance as a fraction (`0.05` is five points); exits 0 decision_met, 1 regression, 3 insufficient evidence"
    )]
    #[arg(long)]
    margin: Option<f64>,
    /// Composable validator JSON/TOML (or `@path/to/validator.json|toml`) evaluated on every replayed step.
    #[arg(long)]
    validator: Option<String>,
    /// Optional output path for the step-replay JSON report.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Emit JSON report to stdout.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
struct RegradeArgs {
    /// Original run directory containing report.json, episodes.jsonl and packs.
    run_dir: PathBuf,
    /// Trusted TOML or JSON file with the replacement assertions and any judge configuration.
    #[arg(long)]
    checks: PathBuf,
    /// Compare to a prior receipt for this selection instead of the original grades.
    #[arg(long)]
    against: Option<PathBuf>,
    /// Save a new receipt outside the original run directory.
    #[arg(long, conflicts_with = "plan")]
    out: Option<PathBuf>,
    /// Restrict to a saved variant ID. Repeat to select more.
    #[arg(long)]
    variant: Vec<String>,
    /// Restrict to a saved scenario ID. Repeat to select more.
    #[arg(long)]
    scenario: Vec<String>,
    /// Maximum concurrent episodes being scored.
    #[arg(long, default_value_t = 4)]
    concurrency: usize,
    /// Positive estimated USD limit for judge calls. External checks manage their own spend.
    #[arg(long, default_value_t = 25.0)]
    budget: f64,
    /// Skip reading and writing cached judge verdicts.
    #[arg(long)]
    no_cache: bool,
    /// Verify saved inputs and count checks without invoking a judge or hook.
    #[arg(long)]
    plan: bool,
    /// Print every row as JSON instead of only changed outcomes.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
struct ArtifactArgs {
    /// Skip writing `.simpack.json` flight recorders into `--out-dir/packs/`.
    #[arg(long)]
    no_simpacks: bool,
    /// Skip rendering the static `report.html` into `--out-dir`.
    #[arg(long)]
    no_html: bool,
}

#[derive(clap::Args)]
struct OutputArgs {
    /// Suppress human progress output on stderr.
    #[arg(long)]
    quiet: bool,
    #[arg(help = "Emit machine-readable RunReport JSON to stdout")]
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
struct RunArgs {
    #[arg(help = "Path to a TOML or JSON RunSpec")]
    spec: PathBuf,
    /// Output directory for `episodes.jsonl`, `report.json`, and optional `packs/` + `report.html`.
    #[arg(long, default_value = ".rsim-out")]
    out_dir: PathBuf,
    /// Preview the execution schedule, local cache matches, grading and statistical resolution without making calls.
    #[arg(long)]
    plan: bool,
    /// Override number of trials per (variant, scenario).
    #[arg(long)]
    trials: Option<usize>,
    /// Override max concurrent episodes.
    #[arg(long)]
    concurrency: Option<usize>,
    /// Override search/pruning strategy.
    #[arg(long, value_enum)]
    strategy: Option<CliStrategy>,
    /// Override total run budget cap in USD.
    #[arg(long)]
    budget: Option<f64>,
    /// Non-inferiority pass-rate loss tolerance as a fraction (`0.05` is five points); sets `[decision].margin`.
    #[arg(long)]
    margin: Option<f64>,
    /// Cap how many scenarios run from the spec/seeds; remaining scenarios are reported as unused capacity.
    #[arg(long)]
    max_scenarios: Option<usize>,
    #[command(flatten)]
    pricing: PricingArgs,
    /// Filter to specific variant ID(s) (repeatable).
    #[arg(long = "variant")]
    variants: Vec<String>,
    /// Filter to specific scenario ID(s) (repeatable).
    #[arg(long = "scenario")]
    scenarios: Vec<String>,
    /// Disable the local SQLite episode and judge cache.
    #[arg(long)]
    no_cache: bool,
    /// Enable causal prefix reuse for isolated-world handler-only and guard-only changes.
    #[arg(long)]
    causal_prefix_reuse: bool,
    #[command(flatten)]
    artifacts: ArtifactArgs,
    #[command(flatten)]
    output: OutputArgs,
}

#[derive(clap::Args)]
struct ForkArgs {
    /// Path to a `.simpack.json` flight recorder.
    simpack: PathBuf,
    /// Zero-based turn index at which to restore the SQLite world and continue.
    #[arg(long, alias = "at-turn", default_value_t = 0)]
    turn: usize,
    /// Override the user message at the fork turn.
    #[arg(long)]
    message: Option<String>,
    /// Override the variant's system prompt.
    #[arg(long)]
    system_prompt: Option<String>,
    /// Override the variant's model.
    #[arg(long)]
    model: Option<String>,
    #[arg(help = "Optional JSON file of RuntimeGuard rules to attach to the forked episode")]
    #[arg(long)]
    guards: Option<PathBuf>,
    /// Additional local model prices for older packs. Saved prices take precedence.
    #[arg(long)]
    pricing_file: Option<PathBuf>,
    /// Optional path to write the forked `EpisodeRecord` JSON.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Emit JSON comparison to stdout.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
struct GuardsArgs {
    /// Path to a guards JSON file (array of rules or `{ "guards": [...] }`).
    guards: PathBuf,
    /// Comma-separated list of known tool names (for reachability analysis).
    #[arg(long, value_delimiter = ',')]
    tools: Vec<String>,
    /// Optional `episodes.jsonl` file whose tool traces are replayed against the guards.
    #[arg(long)]
    traces: Option<PathBuf>,
    /// Emit JSON verification report to stdout.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
struct DiffArgs {
    /// Baseline run directory (or `episodes.jsonl` file).
    baseline: PathBuf,
    /// Candidate run directory (or `episodes.jsonl` file).
    candidate: PathBuf,
    /// Variant ID inside `baseline`. Required when the run contains multiple variants.
    #[arg(long)]
    baseline_variant: Option<String>,
    /// Variant ID inside `candidate`. Required when the run contains multiple variants.
    #[arg(long)]
    candidate_variant: Option<String>,
    /// Pass-rate loss the candidate may have, as a fraction (0.05 is five points). Defaults to the
    /// candidate run's `[decision]` margin; with neither, the candidate must beat the baseline.
    #[arg(long)]
    margin: Option<f64>,
    /// Emit JSON diff summary to stdout.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
struct ReportArgs {
    /// Run output directory containing `report.json` (and optional `packs/`).
    run_dir: PathBuf,
    /// Output path for the HTML file (defaults to `<run_dir>/report.html`).
    #[arg(long)]
    out: Option<PathBuf>,
    /// Emit JSON with the written HTML path.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
struct DiagnoseArgs {
    /// Path to a `.simpack.json` file produced by `rsim run`.
    simpack: PathBuf,
    /// Run single-step leave-one-out context block ablations and a positional recency probe.
    #[arg(long)]
    ablate: bool,
    /// 0-based turn index to ablate (defaults to the final turn).
    #[arg(long)]
    turn: Option<usize>,
    /// Optional validator JSON/TOML (or `@path`) overriding the scenario's validators during `--ablate`.
    #[arg(long)]
    validator: Option<String>,
    /// Emit JSON diagnosis report to stdout.
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum CalibrationSuite {
    Smoke,
    Fast,
    Extended,
}

#[derive(clap::Args)]
struct CalibrateArgs {
    #[arg(
        long,
        value_enum,
        default_value = "smoke",
        help = "Suite to run: smoke (six-regime check), fast (seeded validation, the per-change tier) or extended (same checks, more populations and replications)"
    )]
    suite: CalibrationSuite,
    #[arg(long, help = "Monte Carlo replications per regime or cell [default: smoke 300, fast 60, extended 5000]")]
    replications: Option<usize>,
    #[arg(long, help = "Non-inferiority margin fraction to calibrate against; smoke suite only [default: 0.05]")]
    margin: Option<f64>,
    #[arg(long, help = "Family-wise error rate target alpha; smoke suite only [default: 0.05]")]
    alpha: Option<f64>,
    /// Deterministic PRNG seed.
    #[arg(long, default_value_t = 0xCA11_B8A7)]
    seed: u64,
    /// Emit JSON calibration report to stdout.
    #[arg(long)]
    json: bool,
    #[arg(long, value_name = "DIR", help = "Write validation.json and validation.md here; fast and extended suites only")]
    out: Option<PathBuf>,
}

fn install_signal_handler(reraise_term: bool) -> CancellationToken {
    let cancel = CancellationToken::new();
    let c = cancel.clone();
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut term = signal(SignalKind::terminate()).ok();
            let got_sigterm = tokio::select! {
                _ = tokio::signal::ctrl_c() => false,
                () = async {
                    if let Some(ref mut s) = term {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => true,
            };
            c.cancel();
            kill_tracked_children();
            if reraise_term && got_sigterm {
                rsim_core::target::clear_cli_history_before_exit();
                // SAFETY: SIG_DFL is a valid disposition for SIGTERM.
                unsafe { libc::signal(libc::SIGTERM, libc::SIG_DFL) };
                // SAFETY: re-raise the valid SIGTERM signal so callers observe signal termination.
                unsafe { libc::raise(libc::SIGTERM) };
            }
        }
        #[cfg(not(unix))]
        {
            let _ = reraise_term;
            let _ = tokio::signal::ctrl_c().await;
            c.cancel();
        }
    });
    cancel
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match Box::pin(dispatch(cli)).await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::from(2)
        }
    }
}

async fn dispatch(cli: Cli) -> Result<ExitCode> {
    match cli.command {
        Commands::Proxy(args) => args.execute().await,
        Commands::Import(args) => args.execute(),
        Commands::StepReplay(args) => args.execute().await,
        Commands::Regrade(args) => args.execute().await,
        Commands::Run(args) => args.execute().await,
        Commands::Fork(args) => args.execute().await,
        Commands::Guards(args) => args.execute(),
        Commands::Diff(args) => args.execute(),
        Commands::Report(args) => args.execute(),
        Commands::Diagnose(args) => args.execute().await,
        Commands::Calibrate(args) => args.execute(),
    }
}

impl ProxyArgs {
    async fn execute(self) -> Result<ExitCode> {
        let Self { port, upstream, anthropic_upstream, out, spec_out, budget_usd, pricing, json: json_mode } = self;
        anyhow::ensure!(budget_usd.is_none_or(|cap| cap.is_finite() && cap >= 0.0), "--budget-usd must be finite and nonnegative");
        let cancel = install_signal_handler(false);
        let rates = resolve_cli_pricing(&pricing.into()).await?;
        let mut cfg = ProxyConfig::new(upstream, anthropic_upstream);
        cfg.budget_usd = budget_usd;
        cfg.meter = Arc::new(LlmBackend::new(LlmSpec::default()).with_catalog_pricing(rates.catalog).with_model_pricing(rates.overrides));
        let session_id = cfg.session_id.clone();
        let addr = start_proxy(port, cfg.clone()).await?;
        let base_url = format!("http://{addr}");

        if !json_mode {
            eprintln!("rsim proxy listening on {base_url}");
            eprintln!("  export OPENAI_BASE_URL={base_url}/v1");
            eprintln!("  export ANTHROPIC_BASE_URL={base_url}");
            eprintln!("Press Ctrl-C to stop and write TraceSeeds to {}...", out.display());
        }

        cancel.cancelled().await;
        cfg.wait_for_open_streams(std::time::Duration::from_secs(3)).await;
        let count = cfg.write_seeds(&out)?;
        if let Some(ref sp) = spec_out {
            let seeds = draft_seed_path(sp, &out)?;
            cfg.draft_spec("recorded-session", Some(&seeds)).write_draft(sp)?;
        }

        let captured_calls = cfg.calls.lock().expect("mutex poisoned").len();
        let total_cost_usd = cfg.total_cost_usd();
        if json_mode {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "session_id": session_id,
                    "captured_calls": captured_calls,
                    "exported_seeds": count,
                    "total_cost_usd": total_cost_usd,
                    "out": out.display().to_string(),
                    "spec_out": spec_out.as_ref().map(|p| p.display().to_string()),
                }))?
            );
        } else {
            eprintln!("{}", cfg.spend_report());
            eprintln!("captured {captured_calls} LLM call(s), exported {count} seed(s) to {} (spend: ${total_cost_usd:.4})", out.display());
        }
        Ok(ExitCode::SUCCESS)
    }
}

impl ImportArgs {
    fn execute(self) -> Result<ExitCode> {
        let Self { inputs, out, spec_out, json: json_mode } = self;
        let seeds = read_exports(&inputs)?;
        write_trace_seeds_jsonl(&out, &seeds)?;
        if let Some(ref sp) = spec_out {
            let draft = rsim_core::spec::RunSpec {
                name: "imported-seeds".to_string(),
                trials: 1,
                concurrency: 8,
                strategy: SearchStrategy::Full,
                wave_cache_warming: true,
                budget_usd: 25.0,
                episode_budget_usd: 2.0,
                model_pricing: BTreeMap::default(),
                catalog_pricing: BTreeMap::default(),
                shared_entity_guards: false,
                target: TargetSpec::default(),
                llm: LlmSpec::default(),
                world: rsim_core::spec::WorldSpec { schema_sql: String::new(), seed_sql: String::new(), tools: Vec::new() },
                decision: None,
                max_scenarios: None,
                trace_seeds_file: Some(draft_seed_path(sp, &out)?),
                grade_trace_seeds: false,
                judge_sample_rate: None,
                judge_model: None,
                turn_timeout_secs: None,
                llm_timeout_secs: None,
                judge_llm: None,
                decision_llm: None,
                decision_model: None,
                variants: vec![rsim_core::spec::VariantSpec {
                    id: "baseline".to_string(),
                    name: "Baseline".to_string(),
                    is_baseline: true,
                    model: "mock".to_string(),
                    system_prompt: String::new(),
                    memory: None,
                    skills: Vec::new(),
                    guards_file: None,
                    guards: Vec::new(),
                    mutation: ContextMutation::default(),
                    tool_surface: ToolSurfaceMutation::default(),
                    agent_version: None,
                }],
                scenarios: Vec::new(),
            };
            draft.write_draft(sp)?;
        }
        if json_mode {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "inputs": inputs.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                    "exported_seeds": seeds.len(),
                    "out": out.display().to_string(),
                    "spec_out": spec_out.as_ref().map(|p| p.display().to_string()),
                    "draft": spec_out.as_ref().map(|_| json!({"llm":"mock", "grade_trace_seeds":false})),
                }))?
            );
        } else {
            println!("imported {} trace seed(s) -> {}", seeds.len(), out.display());
            if let Some(path) = spec_out {
                println!("{}: ungraded mock replay. Configure a model and judge before enabling grade_trace_seeds.", path.display());
            }
        }
        Ok(ExitCode::SUCCESS)
    }
}

impl StepReplayArgs {
    async fn execute(self) -> Result<ExitCode> {
        let Self { spec: spec_path, seeds: seeds_path, model, samples, baseline_model, logprobs, margin, validator, out, json: json_mode } =
            self;
        if let Some(m) = margin {
            check_margin(m).map_err(|e| anyhow!("--{e}"))?;
        }
        let parsed_validator = validator.as_deref().map(parse_validator_arg).transpose()?;
        let spec = RunSpec::load(&spec_path)?;
        let spec_dir = spec_path.parent();
        let resolved_seeds = if let Some(ref p) = seeds_path {
            load_trace_seeds(p)?
        } else if let Some(ref rel) = spec.trace_seeds_file {
            let p = resolve_rel(rel, spec_dir);
            load_trace_seeds(&p)?
        } else {
            spec.scenarios.iter().filter_map(|s| s.trace_seed.clone()).collect()
        };
        if resolved_seeds.is_empty() {
            return Err(anyhow!("no trace seeds found (pass --seeds or set trace_seeds_file in spec)"));
        }
        let target_model = model.or_else(|| spec.variants.first().map(|v| v.model.clone())).unwrap_or_else(|| "mock".to_string());
        let opts =
            step_replay::StepReplayOptions { samples, baseline_model, include_logprobs: logprobs, margin, validator: parsed_validator };
        let report = step_replay::run_with_options(&spec, &target_model, resolved_seeds, &opts).await?;
        if let Some(ref out_path) = out {
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(out_path, serde_json::to_string_pretty(&report)?)?;
        }
        if json_mode {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            print_step_replay(&report);
        }
        if report.invalid_candidate_responses > 0 || report.invalid_baseline_responses > 0 || report.validator_errors > 0 {
            return Ok(ExitCode::from(2));
        }
        if report.calls_compared == 0 || report.calls_skipped > 0 || !report.seeds_without_model_calls.is_empty() {
            if !json_mode {
                eprintln!("{}: some seeds or calls could not be fully compared", Outcome::InsufficientEvidence.words());
            }
            return Ok(outcome_exit_code(Outcome::InsufficientEvidence));
        }
        if let Some(ref ev) = report.evidence {
            return Ok(outcome_exit_code(ev.outcome));
        }
        if let Some(vp) = report.validator_passed {
            return Ok(if vp == report.calls_compared { ExitCode::SUCCESS } else { ExitCode::from(1) });
        }
        let ok = report.actions_matched == report.calls_compared;
        Ok(if ok { ExitCode::SUCCESS } else { ExitCode::from(1) })
    }
}

fn print_step_replay(report: &step_replay::Report) {
    println!(
        "step-replay model={} compared={}/{} matched={} (tools_exact={}/{} tool_names={}/{} replies={} exact_reply={}) invalid={} skipped={} empty_seeds={} cost=${:.4}",
        report.model,
        report.calls_compared,
        report.calls_discovered,
        report.actions_matched,
        report.tool_calls_matched,
        report.tool_steps_compared,
        report.tool_names_matched,
        report.tool_steps_compared,
        report.reply_pairs,
        report.exact_reply_text_matches,
        report.invalid_candidate_responses + report.invalid_baseline_responses,
        report.calls_skipped,
        report.seeds_without_model_calls.len(),
        report.cost_usd
    );
    println!(
        "  scope: {} │ each next action was regenerated from a recorded history │ agreement with the recording is not correctness, and a full run may never reach these states",
        report.scope.words()
    );
    if let Some(vp) = report.validator_passed {
        println!("  validator: {vp}/{} passed (errors={})", report.calls_compared, report.validator_errors);
    } else {
        println!("  Exact next-action drift only (ordered tool calls and arguments or literal reply text), not a quality grade.");
    }
    if let (Some(unstable), Some(flip_rate), Some(agree)) = (report.unstable_steps, report.step_flip_rate, report.mean_modal_agreement) {
        println!(
            "  stability ({} samples/step): mean_modal_share={:.1}% unstable_steps={}/{} ({:.1}% flipped)",
            report.samples_per_call,
            agree * 100.0,
            unstable,
            report.calls_compared,
            flip_rate * 100.0
        );
    }
    if let (Some(bm), Some(candidate), Some(baseline)) =
        (&report.baseline_model, report.candidate_recorded_match_rate, report.baseline_recorded_match_rate)
    {
        println!(
            "  Exact matches to the recording ({} paired steps, all draws): candidate={:.1}% baseline({bm})={:.1}%",
            report.paired_steps,
            candidate * 100.0,
            baseline * 100.0
        );
    }
    if let Some(ref ev) = report.evidence {
        println!("  {}", evidence_line(ev));
        if let Some(observed) = &ev.observed {
            println!("      {}", observed_line(observed));
            if let Some(missing) = missing_line(observed) {
                println!("      {missing}");
            }
        }
        println!("      {}", release_line(ev));
        if let Some(next) = next_sentence(ev) {
            println!("      next: {next}");
        }
    }
}

impl RegradeArgs {
    async fn execute(self) -> Result<ExitCode> {
        use rsim_core::regrade::{self, Request, Verdict};
        let Self { run_dir, checks, against, out, variant, scenario, concurrency, budget, no_cache, plan, json } = self;
        let prepared = regrade::prepare(Request {
            run_dir: &run_dir,
            checks: &checks,
            against: against.as_deref(),
            variants: &variant,
            scenarios: &scenario,
            budget_usd: budget,
            concurrency,
            use_cache: !no_cache,
        })?;
        if plan {
            let p = &prepared.preview;
            if json {
                println!("{}", serde_json::to_string_pretty(p)?);
            } else {
                println!(
                    "{} saved episodes │ 0 target calls │ {} rubric checks before reuse │ {} external checks",
                    p.episodes, p.judge_checks, p.external_checks
                );
                println!(
                    "Up to {} episodes at once; estimated judge budget ${:.4}. External checks manage their own spend.",
                    p.concurrency, p.budget_usd
                );
                if p.simulated_judge {
                    println!("Mock judge: scores test the setup, not answer quality.");
                }
            }
            return Ok(ExitCode::SUCCESS);
        }
        let output = out.as_deref().map(|path| regrade::receipt_destination(&run_dir, path)).transpose()?;
        let r = prepared.execute().await?;
        if let (Some(mut file), Some(path)) = (output, out) {
            serde_json::to_writer_pretty(&mut file, &r)?;
            file.persist_noclobber(path).context("cannot save the new receipt")?;
        }
        if json {
            println!("{}", serde_json::to_string_pretty(&r)?);
        } else {
            let label = |v: &Verdict| match v.status {
                GradeStatus::Graded if v.passed => "PASS",
                GradeStatus::Graded => "FAIL",
                GradeStatus::ScoringFailed => "ERROR",
                GradeStatus::Ungraded => "UNGRADED",
                GradeStatus::NotComparable => "NOT COMPARABLE",
            };
            println!(
                "{} saved episodes │ {} changed │ {} failed │ {} unscored │ 0 target calls",
                r.episodes, r.changed, r.failed, r.scoring_failed
            );
            if r.simulated_judge {
                println!("Mock judge: scores test the setup, not answer quality.");
            }
            println!(
                "Judge: {} cached │ {} evaluated │ ${:.6} estimated (excludes external checks)",
                r.judge_cache_hits, r.judge_cache_misses, r.judge_cost_usd
            );
            for row in r.rows.iter().filter(|row| row.changed || row.verdict.status == GradeStatus::ScoringFailed) {
                println!(
                    "  {} / {}#{}: {} ({:.3}) → {} ({:.3}){}",
                    row.variant_id,
                    row.scenario_id,
                    row.trial,
                    label(&row.before),
                    row.before.score,
                    label(&row.verdict),
                    row.verdict.score,
                    if row.verdict.critical_failed { " │ critical failure" } else { "" }
                );
                if let Some(error) = &row.scoring_error {
                    println!("    {error}");
                }
            }
        }
        Ok(if r.scoring_failed > 0 {
            ExitCode::from(2)
        } else if r.failed > 0 {
            ExitCode::from(1)
        } else {
            ExitCode::SUCCESS
        })
    }
}

impl RunArgs {
    async fn execute(self) -> Result<ExitCode> {
        let Self {
            spec: spec_path,
            out_dir,
            plan,
            trials,
            concurrency,
            strategy,
            budget,
            margin,
            max_scenarios,
            pricing,
            variants,
            scenarios,
            no_cache,
            causal_prefix_reuse,
            artifacts: ArtifactArgs { no_simpacks, no_html },
            output: OutputArgs { quiet, json: json_mode },
        } = self;
        if let Some(m) = margin {
            check_margin(m).map_err(|e| anyhow!("--{e}"))?;
        }
        let cancel = install_signal_handler(true);
        let mut spec = RunSpec::load(&spec_path)?;
        spec.materialize_trace_seeds(spec_path.parent())?;
        let mut pricing: PricingOptions = pricing.into();
        let refresh = plan && rsim_core::pricing::needs_catalog_refresh(&pricing);
        if plan {
            pricing.no_fetch = true;
        }
        let rates = resolve_cli_pricing(&pricing).await?;
        spec.catalog_pricing = rates.catalog;
        let mut prices = rates.overrides;
        prices.extend(spec.model_pricing);
        spec.model_pricing = prices;
        if let Some(t) = trials {
            spec.trials = t;
        }
        if let Some(c) = concurrency {
            spec.concurrency = c.max(1);
        }
        if let Some(s) = strategy {
            spec.strategy = s.into();
        }
        if let Some(b) = budget {
            anyhow::ensure!(b.is_finite() && b >= 0.0, "--budget must be finite and nonnegative");
            spec.budget_usd = b;
        }
        if let Some(m) = margin {
            let mut dec = spec.decision.unwrap_or_default();
            dec.margin = Some(m);
            spec.decision = Some(dec);
        }
        if let Some(ms) = max_scenarios {
            anyhow::ensure!(ms >= 1, "--max-scenarios must be at least 1");
            spec.max_scenarios = Some(ms);
        }
        let unused_scenarios = filter_run(&mut spec, &variants, &scenarios)?;

        let opts = RunOptions {
            use_cache: !no_cache,
            save_simpacks: !no_simpacks,
            output_dir: out_dir.clone(),
            quiet: quiet || json_mode,
            spec_dir: spec_path.parent().map(Path::to_path_buf),
            cancel: Some(cancel.clone()),
            unused_scenarios,
            causal_prefix_reuse,
        };

        if plan {
            return preview_run(&mut spec, &opts, refresh, json_mode);
        }
        let mut outcome = execute_run(&spec, &opts).await?;
        if cancel.is_cancelled() {
            return Ok(ExitCode::from(130));
        }

        if !no_html {
            write_run_html(&out_dir, &mut outcome.report, &outcome.records)?;
        }

        if let Some(ref rf) = outcome.report.request_fidelity
            && !rf.ignored_variant_fields.is_empty()
        {
            let mut parts: Vec<String> =
                rf.ignored_variant_fields.iter().map(|(v, fields)| format!("{v} ({})", fields.join(", "))).collect();
            parts.sort();
            eprintln!("warning: Variant fields not applied to recorded requests: {}", parts.join("; "));
        }
        if json_mode {
            println!("{}", serde_json::to_string_pretty(&outcome.report)?);
        } else if !quiet {
            print_run_summary(&outcome.report);
            if let Some(rec) = outcome.records.iter().find(|r| r.grade.status == GradeStatus::ScoringFailed) {
                eprintln!("Scoring failed on {} / {}. Inspect grade.scoring_error in episodes.jsonl.", rec.variant_id, rec.scenario_id);
            }
        }

        Ok(run_exit_code(&outcome.report, &outcome.records))
    }
}

fn write_run_html(out_dir: &Path, report: &mut RunReport, records: &[EpisodeRecord]) -> Result<()> {
    let html_path = out_dir.join("report.html");
    rsim_report::write_html_report(report, records, &html_path)?;
    report.html_report = Some(html_path.display().to_string());
    let report_json_path = out_dir.join("report.json");
    std::fs::write(&report_json_path, serde_json::to_string_pretty(report)?)
        .with_context(|| format!("write report {}", report_json_path.display()))
}

fn filter_run(spec: &mut RunSpec, variants: &[String], scenarios: &[String]) -> Result<usize> {
    if !variants.is_empty() {
        spec.variants.retain(|v| variants.contains(&v.id));
        if spec.variants.is_empty() {
            return Err(anyhow!("no variants matched --variant filter {variants:?}"));
        }
    }
    let mut unused_scenarios = 0usize;
    if !scenarios.is_empty() {
        let before_clusters = spec.distinct_cluster_count();
        spec.scenarios.retain(|s| scenarios.contains(&s.id));
        if spec.scenarios.is_empty() {
            return Err(anyhow!("no scenarios matched --scenario filter {scenarios:?}"));
        }
        unused_scenarios = before_clusters.saturating_sub(spec.distinct_cluster_count());
    }
    Ok(unused_scenarios)
}

fn preview_run(spec: &mut RunSpec, opts: &RunOptions, refresh: bool, json_mode: bool) -> Result<ExitCode> {
    let mut preview = rsim_core::plan::execution_plan(spec, opts)?;
    if refresh && (preview.cache_matches > 0 || preview.regrade_matches > 0 || preview.prefix_reuse_matches > 0) {
        preview.estimated_fresh_cost_usd = None;
        if let Some(ref mut fc) = preview.forecast {
            fc.predicted_total_cost_usd = None;
            fc.predicted_wall_ms = None;
            for cell in &mut fc.cells {
                cell.predicted_cost_usd = None;
                cell.predicted_mean_latency_ms = None;
                cell.predicted_regrade_latency_ms = None;
            }
            fc.forecasted_cells = 0;
            fc.unknown_cells = fc.cells.len();
        }
        preview.warnings.push("Pricing needs a refresh. A changed catalog can invalidate all previewed matches. Use --no-pricing-fetch on both commands to keep the local snapshot.".into());
    }
    if json_mode {
        println!("{}", serde_json::to_string_pretty(&preview)?);
    } else {
        print!("{preview}");
    }
    Ok(ExitCode::SUCCESS)
}

impl ForkArgs {
    async fn execute(self) -> Result<ExitCode> {
        let Self { simpack: pack_path, turn, message, system_prompt, model, guards: guards_path, pricing_file, out, json: json_mode } =
            self;
        let mut pack = SimPack::load(&pack_path)?;
        if let Some(path) = pricing_file {
            let mut rates = rsim_core::llm::load_model_pricing_file(&path)?;
            rates.extend(pack.model_pricing);
            pack.model_pricing = rates;
        }
        let mut variant = pack.effective_variant();
        if let Some(sp) = system_prompt {
            variant.system_prompt = sp;
        }
        if let Some(m) = model {
            variant.model = m;
        }
        if let Some(ref gp) = guards_path {
            let extra_guards = load_guards_file(gp)?;
            variant.guards.extend(extra_guards);
        }

        let (turn_timeout, llm_timeout) = pack.local_timeouts();
        let llm = Arc::new(
            LlmBackend::with_keys_and_timeout(pack.llm_spec.clone(), HashMap::default(), llm_timeout)
                .with_model_pricing(pack.model_pricing.clone()),
        );
        let decision = Arc::new(pack.build_decision_engine(&std::env::temp_dir(), None, HashMap::default()));
        let plane = InterceptPlane::start_with_decision(Arc::clone(&llm), Some(decision)).await?;
        let target = TargetRuntime::start(&pack.target_spec, turn_timeout).await?;
        let forked = fork_simpack_at_turn(&pack, turn, message, Some(&variant), &plane, &target, Some(&llm)).await;
        target.shutdown().await;
        plane.shutdown();
        let forked = forked?;

        if let Some(ref out_path) = out {
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(out_path, serde_json::to_string_pretty(&forked)?)?;
        }

        let orig_passed = pack.episode.grade.status == GradeStatus::Graded && pack.episode.grade.passed && pack.episode.error.is_none();
        let fork_passed = forked.grade.status == GradeStatus::Graded && forked.grade.passed && forked.error.is_none();

        if json_mode {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "simpack": pack_path.display().to_string(),
                    "at_turn": turn,
                    "scope": forked.scope(),
                    "original_passed": orig_passed,
                    "forked_passed": fork_passed,
                    "forked_episode": forked,
                }))?
            );
        } else {
            println!(
                "fork {} @ turn {turn}: original={} -> forked={} (turns={}, tool_calls={}, cost=${:.4})",
                pack.episode.episode_id,
                episode_label(&pack.episode),
                episode_label(&forked),
                forked.turns.len(),
                forked.tool_calls.len(),
                forked.cost_usd
            );
            if let Some(report) = &forked.fork {
                let money = |cost: Option<f64>| cost.map_or_else(|| "unknown".to_owned(), |v| format!("${v:.6}"));
                println!(
                    "  {} seed={} prefix={} incremental={} total equivalent={} remaining episode budget={} fresh run budget={}",
                    match report.mode {
                        rsim_core::pack::ForkMode::Reproduce => "reproduce",
                        rsim_core::pack::ForkMode::Resample => "resample",
                        rsim_core::pack::ForkMode::Counterfactual => "counterfactual",
                    },
                    report.seed,
                    money(report.prefix_cost_usd),
                    money(Some(report.incremental_cost_usd)),
                    money(report.total_equivalent_cost_usd),
                    money(report.remaining_episode_budget_usd),
                    money(Some(report.fresh_run_budget_usd))
                );
                for limit in &report.limitations {
                    println!("  limitation: {limit}");
                }
            }
            if let Some(provenance) = &forked.provenance {
                println!("  {}", provenance.line());
            }
            if let Some(ref err) = forked.error {
                eprintln!("  error: {err}");
            }
        }
        if forked.grade.status == GradeStatus::ScoringFailed {
            return Ok(ExitCode::from(2));
        }
        let fork_ok = forked.error.is_none()
            && !failed_critical(&forked.grade.assertions)
            && (fork_passed || forked.grade.status == GradeStatus::Ungraded);
        Ok(if fork_ok { ExitCode::SUCCESS } else { ExitCode::from(1) })
    }
}

impl GuardsArgs {
    fn execute(self) -> Result<ExitCode> {
        let Self { guards: guards_path, tools, traces, json: json_mode } = self;
        let rules = load_guards_file(&guards_path)?;
        let mut trace_list: Vec<(String, Vec<GuardCallRecord>)> = Vec::new();
        let mut trace_passed: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
        if let Some(ref tp) = traces {
            let raw = std::fs::read_to_string(tp).with_context(|| format!("read traces {}", tp.display()))?;
            for (idx, line) in raw.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let rec = serde_json::from_str::<EpisodeRecord>(trimmed)
                    .map_err(|_| anyhow!("invalid episode in {} at line {}", tp.display(), idx + 1))?;
                let calls = rec
                    .tool_calls
                    .iter()
                    .map(|tc| GuardCallRecord {
                        call_index: tc.index,
                        tool: tc.tool.clone(),
                        args: tc.args.clone(),
                        ok: tc.ok,
                        result: Some(tc.output.clone()),
                    })
                    .collect();
                if rec.grade.status == GradeStatus::Graded {
                    trace_passed.insert(rec.episode_id.clone(), rec.grade.passed && rec.error.is_none());
                }
                trace_list.push((rec.episode_id, calls));
            }
            if trace_list.is_empty() {
                return Err(anyhow!("expected at least one episode in {}", tp.display()));
            }
        }
        let report = verify_guard_set(&rules, &tools, &trace_list);
        let safe = report.valid && report.deadlock_free && report.unreachable_tools.is_empty();
        let wrongly_blocked_traces: Vec<&str> = report
            .trace_checks
            .iter()
            .filter(|c| c.caught && trace_passed.get(&c.trace_id) == Some(&true))
            .map(|c| c.trace_id.as_str())
            .collect();
        let passing_traces = trace_passed.values().filter(|&&p| p).count();
        if json_mode {
            let mut val = serde_json::to_value(&report)?;
            if let Some(obj) = val.as_object_mut()
                && !trace_passed.is_empty()
            {
                obj.insert("passingTraces".into(), json!(passing_traces));
                obj.insert("wronglyBlockedTraces".into(), json!(wrongly_blocked_traces));
            }
            println!("{}", serde_json::to_string_pretty(&val)?);
        } else {
            println!(
                "guards: {} rule(s), valid={}, deadlock_free={}, unreachable={}, issues={}",
                rules.len(),
                report.valid,
                report.deadlock_free,
                report.unreachable_tools.len(),
                report.issues.len()
            );
            if !report.trace_checks.is_empty() {
                let intercepted = report.trace_checks.iter().filter(|c| c.caught).count();
                let wrong_note = if wrongly_blocked_traces.is_empty() {
                    String::new()
                } else {
                    format!(" ({} wrongly blocked passing trace(s) of {passing_traces})", wrongly_blocked_traces.len())
                };
                println!(
                    "  Guards would intercept {intercepted} of {} traces{wrong_note}. Use --json for individual results.",
                    report.trace_checks.len()
                );
            }
            for u in &report.unreachable_tools {
                println!("  UNREACHABLE: {u}");
            }
            for issue in &report.issues {
                println!("  ISSUE [{}]: {}", issue.code, issue.message);
            }
        }
        Ok(if safe { ExitCode::SUCCESS } else { ExitCode::from(1) })
    }
}

impl DiffArgs {
    fn execute(self) -> Result<ExitCode> {
        let Self { baseline, candidate, baseline_variant, candidate_variant, margin, json: json_mode } = self;
        if let Some(m) = margin {
            check_margin(m).map_err(|e| anyhow!("--{e}"))?;
        }
        let summary = diff_run_dirs(&baseline, &candidate, baseline_variant.as_deref(), candidate_variant.as_deref(), margin)?;
        if json_mode {
            println!("{}", serde_json::to_string_pretty(&summary)?);
        } else {
            println!(
                "diff {} ({}) vs {} ({}):",
                summary.baseline_variant, summary.baseline_dir, summary.candidate_variant, summary.candidate_dir
            );
            match &summary.evidence {
                Some(e) => {
                    println!(
                        "  {:.1}% -> {:.1}% (delta {:+.1}%, pairs={}, W/L/T={}/{}/{})",
                        summary.baseline_pass_rate * 100.0,
                        summary.candidate_pass_rate * 100.0,
                        summary.paired_delta * 100.0,
                        summary.paired_episodes,
                        summary.wins,
                        summary.losses,
                        summary.ties
                    );
                    println!("  {}", evidence_line(e));
                    if let Some(observed) = &e.observed {
                        println!("      {}", observed_line(observed));
                        if let Some(missing) = missing_line(observed) {
                            println!("      {missing}");
                        }
                    }
                    println!("      {}", run_release_line(&summary.release));
                    if summary.critical_failures.is_empty()
                        && let Some(next) = next_sentence(e)
                    {
                        println!("      next: {next}");
                    }
                }
                None => {
                    println!("  {}: the two runs share no scored (scenario, trial) pair", Outcome::InsufficientEvidence.words());
                    if let Some(missing) = summary.missing {
                        println!("      {}", missing.line(summary.scheduled_pairs));
                    }
                    println!("      {}", run_release_line(&summary.release));
                }
            }
            if summary.includes_reuse {
                println!("  reused data are not independent new evidence");
            }
            if summary.search_only {
                println!("  exploratory or unknown design: rerun a fixed-horizon full comparison with fresh data (--no-cache) to confirm");
            }
            if let Some(c) = &summary.critical {
                println!("  {}", critical_line(&summary.candidate_variant, c));
            }
            if !summary.critical_failures.is_empty() {
                println!("  critical failures: {}", summary.critical_failures.join(", "));
            }
            if !summary.regressions.is_empty() {
                println!("  trials only the baseline passed: {}", summary.regressions.join(", "));
            }
            if !summary.improvements.is_empty() {
                println!("  trials only the candidate passed: {}", summary.improvements.join(", "));
            }
        }
        Ok(if summary.critical_failures.is_empty() { outcome_exit_code(summary.outcome) } else { ExitCode::from(1) })
    }
}

impl ReportArgs {
    fn execute(self) -> Result<ExitCode> {
        let Self { run_dir, out, json: json_mode } = self;
        let path = rsim_report::rebuild_html_report(&run_dir, out.as_deref())?;
        if json_mode {
            println!("{}", serde_json::to_string_pretty(&json!({ "html_report": path.display().to_string() }))?);
        } else {
            println!("wrote {}", path.display());
        }
        Ok(ExitCode::SUCCESS)
    }
}

impl DiagnoseArgs {
    async fn execute(self) -> Result<ExitCode> {
        let Self { simpack, ablate, turn, validator, json: json_mode } = self;
        let pack = SimPack::load(&simpack)?;
        let parsed_validator = validator.as_deref().map(parse_validator_arg).transpose()?;
        let opts = rsim_core::diagnose::DiagnoseOptions { ablate, turn, validator: parsed_validator };
        let report = rsim_core::diagnose::diagnose_simpack(&pack, &opts).await?;
        if json_mode {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            println!(
                "diagnose {} (variant={} scenario={} model={} turns={}): ~{} est. tokens ({} bytes)",
                report.episode_id,
                report.variant_id,
                report.scenario_id,
                report.model,
                report.turns,
                report.total_estimated_tokens,
                report.total_bytes
            );
            if report.observed_input_tokens > 0 {
                println!(
                    "  observed usage: {} input tokens, {} cache read ({:.1}%)",
                    report.observed_input_tokens,
                    report.observed_cache_read_tokens,
                    report.observed_cache_read_ratio * 100.0
                );
            }
            println!("  context boxes:");
            for b in &report.boxes {
                if b.bytes > 0 {
                    println!("    {:<20} {:>7} tok  ({:>5.1}%, {} item(s))", b.name, b.estimated_tokens, b.share * 100.0, b.item_count);
                }
            }
            if report.prefix_lint.is_empty() {
                println!("  kv-cache prefix lint: clean (0 findings)");
            } else {
                println!("  kv-cache prefix lint ({} finding(s)):", report.prefix_lint.len());
                for f in &report.prefix_lint {
                    println!("    [{}] {}: {}", f.severity, f.code, f.message);
                }
            }
            if let Some(ref ab) = report.ablation {
                println!("  block ablation (turn {}, cost ${:.4}, baseline_passed={:?}):", ab.turn_index, ab.cost_usd, ab.baseline_passed);
                for blk in &ab.blocks {
                    println!(
                        "    {:<16} {:<12} {:>6} tok  action_changed={} flipped={}",
                        blk.block_id, blk.impact, blk.estimated_tokens, blk.action_changed, blk.validator_flipped
                    );
                }
                if let Some(ref rec) = ab.recency_probe {
                    println!("  recency probe ({}): {}", rec.probed_block, rec.detail);
                }
            }
        }
        Ok(ExitCode::SUCCESS)
    }
}

impl CalibrateArgs {
    fn execute(self) -> Result<ExitCode> {
        let Self { suite, replications, margin, alpha, seed, json: json_mode, out } = self;
        let tier = match suite {
            CalibrationSuite::Smoke => None,
            CalibrationSuite::Fast => Some(rsim_core::calibration::Tier::Fast),
            CalibrationSuite::Extended => Some(rsim_core::calibration::Tier::Extended),
        };
        if let Some(tier) = tier {
            anyhow::ensure!(
                margin.is_none() && alpha.is_none(),
                "--margin and --alpha apply to --suite smoke only; the validation suites fix both"
            );
            anyhow::ensure!(replications != Some(0), "--replications must be at least 1");
            return validate_statistics(tier, replications, seed, json_mode, out.as_deref());
        }
        anyhow::ensure!(out.is_none(), "--out needs --suite fast or --suite extended");
        let (replications, margin, alpha) = (replications.unwrap_or(300), margin.unwrap_or(0.05), alpha.unwrap_or(0.05));
        rsim_core::evidence::check_margin(margin).map_err(|e| anyhow!(e))?;
        anyhow::ensure!(alpha.is_finite() && alpha > 0.0 && alpha < 0.5, "--alpha must be in (0, 0.5)");
        let report =
            rsim_core::calibration::run_calibration_suite(&rsim_core::calibration::CalibrationConfig { replications, seed, margin, alpha });
        if json_mode {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            println!(
                "rsim calibrate (replications={}, margin={:.1}%, alpha={:.3}): {}",
                report.config.replications,
                report.config.margin * 100.0,
                report.config.alpha,
                if report.all_passed { "PASS" } else { "FAIL" }
            );
            for r in &report.regimes {
                let rate = r
                    .false_approval_rate
                    .map(|v| format!("false_approval={:.1}%", v * 100.0))
                    .or_else(|| r.false_rejection_rate.map(|v| format!("false_rejection={:.1}%", v * 100.0)))
                    .unwrap_or_default();
                let status = if r.passed { "ok" } else { "FAIL" };
                println!(
                    "  [{status}] {:<28} {rate} (limit <= {:.1}%) | met={} reg={} ins={}",
                    r.name,
                    r.max_allowed_error * 100.0,
                    r.decision_met_count,
                    r.regression_count,
                    r.insufficient_count
                );
            }
        }
        Ok(if report.all_passed { ExitCode::SUCCESS } else { ExitCode::from(1) })
    }
}

fn validate_statistics(
    tier: rsim_core::calibration::Tier,
    replications: Option<usize>,
    seed: u64,
    json_mode: bool,
    out: Option<&Path>,
) -> Result<ExitCode> {
    use rsim_core::calibration::{ValidationConfig, render_markdown, run_validation_suite};
    let defaults = ValidationConfig::new(tier);
    let report = run_validation_suite(&ValidationConfig { replications: replications.unwrap_or(defaults.replications), seed, ..defaults })?;
    if let Some(dir) = out {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        std::fs::write(dir.join("validation.json"), serde_json::to_string_pretty(&report)?)
            .with_context(|| format!("write validation.json in {}", dir.display()))?;
        std::fs::write(dir.join("validation.md"), render_markdown(&report))
            .with_context(|| format!("write validation.md in {}", dir.display()))?;
    }
    if json_mode {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "rsim calibrate --suite {} (replications={}, seed={}): {}",
            report.config.tier.name(),
            report.config.replications,
            report.config.seed,
            if report.all_passed { "PASS" } else { "FAIL" }
        );
        println!(
            "  {} of {} gating checks passed: {} enumerated cases, {} Monte Carlo cells, {} negative controls, {} inference paths",
            report.summary.gating - report.summary.failed.len().min(report.summary.gating),
            report.summary.gating,
            report.exact.len(),
            report.cells.len(),
            report.controls.len(),
            report.paths.len()
        );
        for failure in &report.summary.failed {
            println!("  [FAIL] {failure}");
        }
        if let Some(dir) = out {
            println!("  wrote {} and {}", dir.join("validation.json").display(), dir.join("validation.md").display());
        }
    }
    Ok(if report.all_passed { ExitCode::SUCCESS } else { ExitCode::from(1) })
}

fn print_run_summary(report: &RunReport) {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "\nrsim {} ({}) │ {} episodes ({} cached, {} pruned) │ {:.2}s │ ${:.4}",
        report.spec_name,
        report.run_id,
        report.completed_episodes,
        report.cache_hits,
        report.pruned_episodes,
        report.wall_ms as f64 / 1_000.0,
        report.total_cost_usd
    );
    push_variant_table(&mut out, &report.variants);
    for v in &report.variants {
        if let Some(reason) = &v.prune_reason {
            out.push_str(&format!("  {}: {reason}; {} episodes skipped; saved cost unknown\n", v.variant_id, v.pruned_episodes));
        }
    }
    push_paired_lines(&mut out, &report.variants);
    push_decision_lines_with_unused(&mut out, &report.variants, report.unused_scenarios);
    if let Some(step) = &report.next_step
        && matches!(step.action.as_str(), "SHIP_WINNER" | "DECISION_MET" | "CONFIRM_END_TO_END")
    {
        out.push_str(&format!("  advice: {}\n", step.rationale));
    }
    if !report.sets.is_empty() {
        push_sets(&mut out, &report.sets);
    }
    if let Some(ref rf) = report.request_fidelity {
        let _ = writeln!(out, "  First request matched the recording in {} of {} replay episodes.", rf.matched, rf.episodes);
    }
    if let Some(scope) = &report.scope {
        let _ = writeln!(out, "  {}", scope.episodes_line());
    }
    if let Some(ref release) = report.release {
        out.push_str(&format!("  {}\n", run_release_line(release)));
    }
    for w in &report.warnings {
        let _ = writeln!(out, "  warning: {w}");
    }
    if let Some(ref html) = report.html_report {
        let _ = writeln!(out, "  html: {html}");
    }
    if let Some(ref dir) = report.run_dir {
        let _ = writeln!(out, "  out:  {dir}");
    }
    print!("{out}");
}

fn parse_validator_arg(raw: &str) -> Result<rsim_core::spec::AssertionSpec> {
    let text = if let Some(path) = raw.strip_prefix('@') {
        std::fs::read_to_string(path).with_context(|| format!("read validator file {path}"))?
    } else {
        raw.to_string()
    };
    let trimmed = text.trim();
    if trimmed.starts_with('{') {
        serde_json::from_str(trimmed).context("parse --validator JSON")
    } else {
        toml::from_str(trimmed).context("parse --validator TOML")
    }
}

fn episode_label(record: &EpisodeRecord) -> &'static str {
    if record.error.is_some() || record.grade.status == GradeStatus::ScoringFailed {
        "ERROR"
    } else if failed_critical(&record.grade.assertions) {
        "FAIL"
    } else {
        match record.grade.status {
            GradeStatus::Graded if record.grade.passed => "PASS",
            GradeStatus::Graded => "FAIL",
            GradeStatus::Ungraded => "UNGRADED",
            GradeStatus::NotComparable => "NOT COMPARABLE",
            GradeStatus::ScoringFailed => "ERROR",
        }
    }
}

fn run_exit_code(report: &RunReport, records: &[EpisodeRecord]) -> ExitCode {
    if records.is_empty() || records.iter().any(|r| r.error.is_some() || r.grade.status == GradeStatus::ScoringFailed) {
        return ExitCode::from(2);
    }
    let success = if report.budget_exhausted { outcome_exit_code(Outcome::InsufficientEvidence) } else { ExitCode::SUCCESS };
    if report.variants.len() > 1 {
        let candidates = || report.variants.iter().filter(|v| !v.is_baseline);
        if candidates().any(|v| v.critical.is_some_and(|c| c.failed > 0)) {
            return ExitCode::from(1);
        }
        if report.decision.is_none() {
            let worse = candidates().any(|v| matches!(v.verdict.as_str(), "WORSE" | "PRUNED (WORSE)" | "REGRESSION FAIL"));
            return if worse { ExitCode::from(1) } else { success };
        }
        let outcome = |v: &rsim_core::stats::VariantComparison| v.evidence.as_ref().map_or(Outcome::InsufficientEvidence, |e| e.outcome);
        return [Outcome::Regression, Outcome::InsufficientEvidence]
            .into_iter()
            .find(|o| candidates().any(|v| outcome(v) == *o))
            .map_or(success, outcome_exit_code);
    }
    if records.iter().any(|r| failed_critical(&r.grade.assertions)) {
        return ExitCode::from(1);
    }
    let all_passed = records.iter().filter(|r| r.grade.status == GradeStatus::Graded).all(|r| r.grade.passed);
    if all_passed { success } else { ExitCode::from(1) }
}

fn outcome_exit_code(outcome: Outcome) -> ExitCode {
    match outcome {
        Outcome::DecisionMet => ExitCode::SUCCESS,
        Outcome::Regression => ExitCode::from(1),
        Outcome::InsufficientEvidence => ExitCode::from(3),
    }
}

fn load_guards_file(path: &Path) -> Result<Vec<RuntimeGuard>> {
    let raw = if path == Path::new("-") {
        use std::io::Read as _;
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf).context("read guards JSON from stdin")?;
        buf
    } else {
        std::fs::read_to_string(path).with_context(|| format!("read guards file {}", path.display()))?
    };
    let val: serde_json::Value = serde_json::from_str(&raw).context("parse guards JSON")?;
    if val.is_array() {
        return serde_json::from_value(val).context("parse guards array");
    }
    if let Some(arr) = val.get("guards") {
        return serde_json::from_value(arr.clone()).context("parse guards.guards array");
    }
    Err(anyhow!("guards JSON must be an array or an object with a `guards` array"))
}

fn load_trace_seeds(path: &Path) -> Result<Vec<TraceSeedSpec>> {
    let raw = std::fs::read_to_string(path).with_context(|| format!("read trace seeds {}", path.display()))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.starts_with('[') {
        return serde_json::from_str(trimmed).context("parse trace seeds JSON array");
    }
    let mut out = Vec::new();
    for (idx, line) in trimmed.lines().enumerate() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        out.push(serde_json::from_str(l).with_context(|| format!("parse trace seed JSONL line {}", idx + 1))?);
    }
    Ok(out)
}

fn resolve_rel(rel: &str, base_dir: Option<&Path>) -> PathBuf {
    let p = Path::new(rel);
    if p.is_absolute() || p.exists() {
        p.to_path_buf()
    } else if let Some(dir) = base_dir {
        dir.join(p)
    } else {
        p.to_path_buf()
    }
}

fn draft_seed_path(draft: &Path, seeds: &Path) -> Result<String> {
    let dir = draft.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let seeds = seeds.canonicalize()?;
    Ok(seeds.strip_prefix(dir.canonicalize()?).unwrap_or(&seeds).display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn imported_json_draft_is_a_loadable_spec() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let spec = dir.join("draft.json");
        let input = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/import-otlp.json");
        let _ = Box::pin(dispatch(Cli {
            command: Commands::Import(ImportArgs {
                inputs: vec![input],
                out: dir.join("seeds.jsonl"),
                spec_out: Some(spec.clone()),
                json: false,
            }),
        }))
        .await
        .unwrap();
        let result = RunSpec::load(&spec);
        std::fs::remove_dir_all(dir).unwrap();
        result.unwrap();
    }

    #[test]
    fn commands_accept_offline_pricing_overrides() {
        for args in [
            vec!["rsim", "fork", "saved.simpack.json", "--pricing-file", "rates.json"],
            vec!["rsim", "run", "sim.toml", "--pricing-source", "none", "--pricing-file", "rates.json", "--no-pricing-fetch"],
            vec!["rsim", "proxy", "--pricing-source", "none", "--model-pricing", "rates.json", "--no-pricing-fetch"],
        ] {
            Cli::try_parse_from(args).unwrap();
        }
    }
}
