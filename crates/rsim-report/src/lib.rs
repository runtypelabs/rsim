use anyhow::{Context, Result, bail};
use rsim_core::evidence::{
    CriticalChecks, Evidence, Outcome, PLAN_POWER, PlanAction, ReleaseStatus, contract_words, missing_line, percent,
};
use rsim_core::grader::{AssertionOutcome, GradeStatus};
use rsim_core::intercept::RecordedToolCall;
use rsim_core::pack::{EpisodeRecord, SimPack};
use rsim_core::scheduler::RunReport;
use rsim_core::stats::{
    MIN_DISCORDANT_PAIRS_FOR_TEST, MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT, MIN_PAIRED_OBSERVATIONS_FOR_VERDICT, PairedConclusion,
    PairedTest, Unscorable, VariantComparison, wilson_interval,
};
use serde_json::Value as JsonValue;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

const MAX_LISTED_CONVERSATIONS: usize = 250;

/// Write the static `report.html` for a finished run: one file, no script, no network requests.
pub fn write_html_report(report: &RunReport, episodes: &[EpisodeRecord], out_path: &Path) -> Result<()> {
    std::fs::write(out_path, render_html_report(report, episodes)).with_context(|| format!("write {}", out_path.display()))
}

/// Rebuild `report.html` from `report.json` and `episodes.jsonl`, a legacy event log, or saved packs.
pub fn rebuild_html_report(run_dir: &Path, out: Option<&Path>) -> Result<PathBuf> {
    let report_path = if run_dir.is_file() { run_dir.to_path_buf() } else { run_dir.join("report.json") };
    let mut report: RunReport = serde_json::from_str(&std::fs::read_to_string(&report_path)?)?;
    let run_dir = report_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let here = std::fs::canonicalize(run_dir).unwrap_or_else(|_| run_dir.to_path_buf());
    report.run_dir = Some(here.display().to_string());
    let episodes = load_run_episodes(run_dir, &report.run_id)?;
    let out_path = out.map_or_else(|| run_dir.join("report.html"), Path::to_path_buf);
    write_html_report(&report, &episodes, &out_path)?;
    Ok(out_path)
}

fn load_run_episodes(run_dir: &Path, run_id: &str) -> Result<Vec<EpisodeRecord>> {
    let canonical = run_dir.join("episodes.jsonl");
    if canonical.try_exists()? {
        return rsim_core::comparison::load_episodes(&canonical, Some(run_id));
    }
    // Legacy event logs may contain several runs.
    let events = run_dir.join("events.jsonl");
    if events.try_exists()? {
        use std::io::{BufRead, BufReader};
        let mut episodes = Vec::new();
        for (i, line) in BufReader::new(std::fs::File::open(&events)?).lines().enumerate() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let ep: EpisodeRecord = serde_json::from_str(&line).with_context(|| format!("parse line {} of {}", i + 1, events.display()))?;
            if ep.run_id == run_id {
                episodes.push(ep);
            }
        }
        if !episodes.is_empty() || !run_dir.join("packs").is_dir() {
            return Ok(episodes);
        }
    }
    let packs_dir = run_dir.join("packs");
    if !packs_dir.is_dir() {
        bail!("{} has neither episodes.jsonl nor a packs directory", run_dir.display());
    }
    let mut paths = Vec::new();
    collect_packs(&packs_dir, &mut paths)?;
    paths.sort();
    paths
        .iter()
        .filter_map(|p| match SimPack::load(p) {
            Ok(pack) if pack.episode.run_id == run_id => Some(Ok(pack.episode)),
            Ok(_) => None,
            Err(err) => Some(Err(err)),
        })
        .collect()
}

fn collect_packs(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let path = entry?.path();
        if path.is_dir() {
            collect_packs(&path, out)?;
        } else if path.to_string_lossy().ends_with(".simpack.json") {
            out.push(path);
        }
    }
    Ok(())
}

#[must_use]
pub fn render_html_report(report: &RunReport, episodes: &[EpisodeRecord]) -> String {
    let ctx = Ctx::new(report, episodes);
    let mut h = String::with_capacity(64 * 1024 + episodes.len() * 4096);
    h.push_str("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n");
    h.push_str("<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\n");
    h.push_str("<meta name=\"color-scheme\" content=\"light dark\">\n");
    let _ = writeln!(h, "<title>{}</title>", esc(&report.spec_name));
    h.push_str("<style>");
    h.push_str(CSS);
    h.push_str("</style>\n</head>\n<body>\n<main class=\"page\">\n");

    render_header(&mut h, &ctx);
    render_outcome(&mut h, &ctx);
    render_what_to_fix(&mut h, &ctx);
    render_scorecard(&mut h, &ctx);
    render_sets(&mut h, &ctx);
    render_conversations(&mut h, &ctx);
    render_run_details(&mut h, &ctx);

    h.push_str("</main>\n</body>\n</html>\n");
    h
}

struct Ctx<'a> {
    report: &'a RunReport,
    episodes: &'a [EpisodeRecord],
    variants: Vec<&'a VariantComparison>,
    multi: bool,
}

impl<'a> Ctx<'a> {
    fn release_approved(&self) -> bool {
        self.report.scope.is_some()
            && self.report.release.as_ref().is_some_and(|r| r.requested && r.supported && r.status == ReleaseStatus::Approved)
    }

    fn new(report: &'a RunReport, episodes: &'a [EpisodeRecord]) -> Self {
        let mut variants: Vec<&VariantComparison> = report.variants.iter().collect();
        variants.sort_by_key(|v| !v.is_baseline);
        let multi = variants.len() > 1;
        Self { report, episodes, variants, multi }
    }

    fn baseline(&self) -> Option<&'a VariantComparison> {
        self.variants.first().copied()
    }

    fn slot(&self, variant_id: &str) -> usize {
        self.variants.iter().position(|v| v.variant_id == variant_id).unwrap_or(0)
    }

    fn name_of(&self, variant_id: &str) -> String {
        self.variants.iter().find(|v| v.variant_id == variant_id).map_or_else(|| variant_id.to_string(), |v| v.variant_name.clone())
    }

    fn lead(&self) -> Option<&'a VariantComparison> {
        if !self.multi {
            return None;
        }
        let target = self.report.next_step.as_ref().and_then(|n| n.target_variant.as_deref());
        if let Some(id) = target
            && let Some(v) = self.variants.iter().find(|v| v.variant_id == id)
        {
            return Some(v);
        }
        self.variants.iter().filter(|v| !v.is_baseline).max_by(|a, b| a.pass_rate.total_cmp(&b.pass_rate)).copied()
    }
}

fn count_from_rate(rate: f64, total: usize) -> usize {
    (rate * total as f64).round() as usize
}

fn passed_count(v: &VariantComparison) -> usize {
    count_from_rate(v.pass_rate, v.completed)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Ended {
    Errored,
    Failed,
    NotScored,
    NotComparable,
    Passed,
}

fn ended(ep: &EpisodeRecord) -> Ended {
    if ep.grade.status == GradeStatus::NotComparable {
        Ended::NotComparable
    } else if ep.error.is_some() {
        Ended::Errored
    } else if ep.grade.status != GradeStatus::Graded {
        Ended::NotScored
    } else if ep.grade.passed {
        Ended::Passed
    } else {
        Ended::Failed
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CheckState {
    Failed,
    NotScored,
    Passed,
}

fn check_state(a: &AssertionOutcome) -> CheckState {
    if a.passed {
        CheckState::Passed
    } else if a.not_scored() {
        CheckState::NotScored
    } else {
        CheckState::Failed
    }
}

fn ended_word(e: Ended) -> &'static str {
    match e {
        Ended::Passed => "Passed",
        Ended::Failed => "Failed",
        Ended::NotScored => "Not scored",
        Ended::NotComparable => "Not comparable",
        Ended::Errored => "Didn't finish",
    }
}

// ---------------------------------------------------------------- header

fn render_header(h: &mut String, ctx: &Ctx<'_>) {
    let r = ctx.report;
    let mut meta = vec![plural(r.completed_episodes, "conversation")];
    if r.completed_episodes < r.planned_episodes {
        meta[0] = format!("{} of {} conversations", r.completed_episodes, r.planned_episodes);
    }
    meta.push(format!("took {}", duration_ms(r.wall_ms)));
    meta.push(format!("{} spent", spend(r.total_cost_usd)));
    let _ = writeln!(h, "<header class=\"top\"><h1>{}</h1><p class=\"meta\">{}</p></header>", esc(&r.spec_name), esc(&meta.join(", ")));
    if let Some(c) = r.replay_coverage {
        let _ = writeln!(
            h,
            "<p class=\"meta\">{}. {} of {} replay episodes had misses and are not comparable.</p>",
            esc(&c.description()),
            c.episodes_with_misses,
            c.episodes
        );
    }
    if let Some(f) = &r.request_fidelity {
        let _ = writeln!(h, "<p class=\"meta\">{}.</p>", esc(&f.description()));
        if let Some(ignored) = f.ignored_description() {
            let _ = writeln!(h, "<p class=\"meta\">{}.</p>", esc(&ignored));
        }
    }
}

// ---------------------------------------------------------------- outcome card

struct Pill {
    text: &'static str,
    tone: &'static str,
}

fn band_pill(rate: f64, scored: usize) -> Pill {
    if scored == 0 {
        Pill { text: "Can\u{2019}t tell yet", tone: "neutral" }
    } else if rate < 0.5 {
        Pill { text: "Needs work", tone: "bad" }
    } else if rate >= 0.95 {
        Pill { text: "Almost perfect", tone: "ok" }
    } else {
        Pill { text: "Worth fixing", tone: "warn" }
    }
}

fn rule_met(v: &VariantComparison) -> bool {
    v.evidence.as_ref().is_some_and(|e| e.outcome == Outcome::DecisionMet && e.release.approved())
}

struct SourceRange {
    mean: f64,
    low: f64,
    high: f64,
    level: f64,
}

fn source_range(v: &VariantComparison) -> Option<SourceRange> {
    let e = v.evidence.as_ref()?;
    Some(SourceRange { mean: e.observed.as_ref()?.source_mean?, low: v.ci_low?, high: v.ci_high?, level: e.direction_confidence()? })
}

fn range_words(r: &SourceRange) -> String {
    format!(
        "source mean {}, {}% confidence range {} to {}",
        points(r.mean * 100.0),
        percent(r.level),
        signed_num(r.low * 100.0),
        signed_num(r.high * 100.0)
    )
}

fn action_pill(action: &str, target_met: bool) -> Pill {
    match action {
        "SHIP_WINNER" | "DECISION_MET" if !target_met => Pill { text: "Can\u{2019}t tell yet", tone: "neutral" },
        "SHIP_WINNER" => Pill { text: "Worth shipping", tone: "ok" },
        "DECISION_MET" => Pill { text: "Decision met", tone: "ok" },
        "FIX_EXECUTION" => Pill { text: "Execution error", tone: "bad" },
        "RUN_MORE_TRIALS" | "REGRESSION_PASSED_NEED_MORE_SCENARIOS" => Pill { text: "Promising", tone: "warn" },
        "CRITICAL_CHECK_FAILED" => Pill { text: "Not safe to ship", tone: "bad" },
        "INCONCLUSIVE_UNDER_NOISE_FLOOR" => Pill { text: "Too close to call", tone: "neutral" },
        "KEEP_BASELINE_AND_FORK_FAILURES" => Pill { text: "Not worth shipping", tone: "bad" },
        _ => Pill { text: "Can\u{2019}t tell yet", tone: "neutral" },
    }
}

struct Recommendation {
    title: String,
    detail: String,
}

fn recommendation(ctx: &Ctx<'_>, failures: usize, unscored: usize) -> Option<Recommendation> {
    let step = ctx.report.next_step.as_ref()?;
    let target = step.target_variant.as_deref().map_or_default(|id| ctx.name_of(id));
    let target_v = step.target_variant.as_deref().and_then(|id| ctx.variants.iter().find(|v| v.variant_id == id).copied());
    let delta_pts = target_v.and_then(|v| v.paired_delta).unwrap_or(0.0) * 100.0;
    let rule_reason = target_v.and_then(|v| v.evidence.as_ref()).map(|e| e.release.reason.clone()).unwrap_or_default();
    let approved = ctx.release_approved();
    let rec = match step.action.as_str() {
        "NO_OUTCOME_GRADING" => return None,
        "SHIP_WINNER" | "DECISION_MET" if target_v.is_some_and(rule_met) && !approved || target_v.and_then(|v| v.evidence.as_ref()).is_some_and(|e| e.release.status == ReleaseStatus::NotRequested) => Recommendation {
            title: format!("Review {target}"),
            detail: "Advice alone is not release approval. Check the release decision for the whole run.".into(),
        },
        "SHIP_WINNER" | "DECISION_MET" if !target_v.is_some_and(rule_met) => Recommendation {
            title: "Compare this run again".into(),
            detail: "This report carries no reading of the release rule for the leading version. Run rsim diff on the saved run to apply it before deciding.".into(),
        },
        "REPLAY_INCOMPLETE" => Recommendation {
            title: "Inspect the incomplete replay".into(),
            detail: "Check recordings, execution errors and failed turn or cost limits.".into(),
        },
        "CHECK_REPLAY_COVERAGE" => Recommendation {
            title: "Check the recordings".into(),
            detail: "At least one conversation requested a tool answer missing from its recording. Inspect those calls before comparing outcomes.".into(),
        },
        "FIX_SCORING_OR_ASSERTIONS" => Recommendation {
            title: "Make the conversations scoreable".into(),
            detail: "No conversation was scored. Add checks to the scenarios or fix the judge errors, then run again.".into(),
        },
        "RERUN_FULL_TO_CONFIRM" | "CONFIRM_END_TO_END" => Recommendation { title: format!("Confirm {target}"), detail: step.rationale.clone() },
        "SHIP_WINNER" => {
            let (w, l, t, k) = target_v.map_or_default(|v| (v.wins, v.losses, v.ties, v.distinct_scenarios));
            Recommendation {
                title: format!("Ship {target}"),
                detail: format!(
                    "The release rule favors it when each source has equal weight. The observed pair-weighted difference was {} across {}. Conversation by conversation it did better in {}, worse in {} and the same in {}. {rule_reason}",
                    points(delta_pts),
                    plural(k, "scenario"),
                    w,
                    l,
                    t
                ),
            }
        }
        "REGRESSION_PASSED_NEED_MORE_SCENARIOS" => {
            let (w, k) = target_v.map_or_default(|v| (v.wins, v.distinct_scenarios));
            Recommendation {
                title: "Add scenarios before shipping".into(),
                detail: format!(
                    "{target} fixed {} and broke none across {}. A verdict needs at least {} scenarios and {} paired conversations.",
                    plural(w, "conversation"),
                    plural(k, "scenario"),
                    MIN_INDEPENDENT_SCENARIOS_FOR_VERDICT,
                    MIN_PAIRED_OBSERVATIONS_FOR_VERDICT
                ),
            }
        }
        "FIX_EXECUTION" => Recommendation {
            title: "Fix the run before comparing".into(),
            detail: "A target or grader failed. Check the affected conversations and rerun the comparison.".into(),
        },
        "RUN_MORE_TRIALS" => Recommendation {
            title: "Run more trials".into(),
            detail: format!(
                "{target} is {} above the baseline, but the evidence does not yet separate that from no change. Run again with a higher --trials.",
                points(delta_pts)
            ),
        },
        "DECISION_MET" => {
            let e = target_v.and_then(|v| v.evidence.as_ref());
            Recommendation {
                title: format!("{target} met the decision"),
                detail: match e {
                    Some(e) => format!("It is {}. {rule_reason}", contract_words(e.margin)),
                    None => String::new(),
                },
            }
        }
        "CRITICAL_CHECK_FAILED" => {
            let c = target_v.and_then(|v| v.critical).unwrap_or(CriticalChecks { episodes: 0, failed: 0, failure_rate_upper: None });
            Recommendation {
                title: "Fix the critical check first".into(),
                detail: format!(
                    "{target} failed a critical check in {} of {}. That blocks it whatever the comparison says.",
                    c.failed,
                    plural(c.episodes, "conversation")
                ),
            }
        }
        "ADD_SCENARIOS" | "ADD_TRIALS" => return more_data_recommendation(ctx, &target, target_v),
        _ => default_recommendation(ctx, failures, unscored),
    };
    Some(rec)
}

fn more_data_recommendation(ctx: &Ctx<'_>, target: &str, target_v: Option<&VariantComparison>) -> Option<Recommendation> {
    let (e, plan) = target_v.and_then(|v| v.evidence.as_ref()).and_then(|e| e.plan.as_ref().map(|p| (e, p)))?;
    let cost = plan.cost_usd.map_or_default(|c| format!(", about {}", usd(c)));
    let assumed = if plan.assumed_difference == 0.0 {
        "there is no true difference".to_string()
    } else {
        format!("the true difference is {}", points(plan.assumed_difference * 100.0))
    };
    let size = format!(
        "{} more {}{cost}, a normal-approximation planning estimate with an {:.0}% chance of separating the result from the threshold if {assumed}. The confidence interval and the release rule are stricter, and approval still needs the release rule",
        plan.extra_episodes,
        if plan.extra_episodes == 1 { "conversation" } else { "conversations" },
        PLAN_POWER * 100.0
    );
    let resolves = match e.interval {
        Some(_) => format!(
            "This run cannot tell whether {target} is {}: its confidence interval for the source mean has a half-width of {}.",
            contract_words(e.margin),
            points_unsigned(e.detectable_difference * 100.0)
        ),
        None => format!("This run cannot tell whether {target} is {}, and it supports no confidence interval.", contract_words(e.margin)),
    };
    let floor = match e.interval {
        Some(_) => format!(
            " More trials alone cannot reduce the half-width below {} with {}.",
            points_unsigned(e.trial_floor * 100.0),
            plural(e.clusters, "independent source")
        ),
        None => String::new(),
    };
    Some(match plan.action {
        PlanAction::AddScenarios => {
            let unused = if ctx.report.unused_scenarios > 0 {
                format!(" ({} unused in this spec; include them first.)", plural(ctx.report.unused_scenarios, "independent source"))
            } else {
                String::new()
            };
            Recommendation {
                title: format!("Add scenarios to reach {} independent sources", plan.scenarios),
                detail: format!("{resolves}{floor} At {} each that is {size}.{unused}", plural(plan.trials, "trial")),
            }
        }
        PlanAction::AddTrials => Recommendation {
            title: format!("Run {} trials", plan.trials),
            detail: format!(
                "{resolves} Raising --trials on the same {} is {size}.",
                plural(e.matched_scenarios.max(e.clusters), "scenario")
            ),
        },
    })
}

fn default_recommendation(ctx: &Ctx<'_>, failures: usize, unscored: usize) -> Recommendation {
    if !ctx.multi && failures == 0 && unscored > 0 {
        Recommendation {
            title: "Score the remaining conversations".into(),
            detail: format!(
                "Every scored conversation passed, but {} not scored or did not finish. Add checks to those scenarios or fix their errors, then run again.",
                if unscored == 1 { "1 was".to_string() } else { format!("{unscored} were") }
            ),
        }
    } else if !ctx.multi && failures == 0 {
        Recommendation {
            title: "Add harder scenarios".into(),
            detail: "Every scored conversation passed. Scenarios that probe edge cases would show where the agent breaks.".into(),
        }
    } else if !ctx.multi {
        Recommendation {
            title: "Fix the failing conversations".into(),
            detail: "Replay a failed conversation from its first turn with its rsim fork command, change the agent, and run again.".into(),
        }
    } else {
        Recommendation {
            title: "Keep the baseline".into(),
            detail: "No version beat it clearly. Replay a failed conversation with its rsim fork command to find a fix.".into(),
        }
    }
}

fn render_outcome(h: &mut String, ctx: &Ctx<'_>) {
    let r = ctx.report;
    let Some(base) = ctx.baseline() else {
        return;
    };
    let failed_eps: Vec<&EpisodeRecord> = ctx.episodes.iter().filter(|e| ended(e) != Ended::Passed).collect();
    let scored: usize = ctx.variants.iter().map(|v| v.completed).sum();

    let (headline, sentence, pill) = if scored == 0 {
        let headline = if r.next_step.as_ref().is_some_and(|n| matches!(n.action.as_str(), "NO_OUTCOME_GRADING" | "REPLAY_INCOMPLETE")) {
            "No outcome grading configured"
        } else {
            "No conversation was scored"
        };
        (headline.into(), String::new(), band_pill(0.0, 0))
    } else if let Some(lead) = ctx.lead() {
        let headline = format!(
            "{} passed {} of {} conversations, against {} of {} for {}",
            lead.variant_name,
            passed_count(lead),
            lead.completed,
            passed_count(base),
            base.completed,
            base.variant_name
        );
        let sentence = match (lead.paired_delta, source_range(lead)) {
            (Some(d), Some(range)) => format!(
                "On the same scenarios that is {}. Counting each independent source once: {} points. The range does not decide a release.",
                points(d * 100.0),
                range_words(&range)
            ),
            (Some(d), None) => format!(
                "On the same scenarios that is {}. No confidence range: that takes a finished fixed design with two or more independent sources.",
                points(d * 100.0)
            ),
            _ => String::new(),
        };
        let action = r.next_step.as_ref().map(|n| n.action.as_str()).unwrap_or("");
        let approved = ctx.release_approved();
        let pill = if matches!(action, "SHIP_WINNER" | "DECISION_MET") && !approved && r.release.is_some() {
            Pill { text: "Review candidate", tone: "neutral" }
        } else {
            action_pill(action, approved && rule_met(lead))
        };
        (headline, sentence, pill)
    } else {
        let headline = if base.completed == 0 {
            "No conversation was scored".to_string()
        } else {
            format!("{} of {} conversations passed", passed_count(base), base.completed)
        };
        let mut names: Vec<String> = Vec::new();
        for e in &failed_eps {
            if !names.contains(&e.scenario_name) {
                names.push(e.scenario_name.clone());
            }
        }
        let opener = if failed_eps.iter().all(|e| ended(e) == Ended::Failed) { "The failures were in" } else { "The others were in" };
        let sentence = if names.is_empty() { String::new() } else { format!("{opener} {}.", join_names(&names, 3, "scenario")) };
        (headline, sentence, band_pill(base.pass_rate, scored))
    };

    let mut chips: Vec<(String, &str)> = Vec::new();
    if r.total_guard_blocks > 0 {
        chips.push((format!("Guards blocked {}", plural(r.total_guard_blocks, "tool call")), "neutral"));
    }
    let not_scored: usize = ctx.variants.iter().map(|v| v.ungraded).sum();
    if not_scored > 0 {
        chips.push((format!("{} not scored", plural(not_scored, "conversation")), "warn"));
    }
    if r.pruned_episodes > 0 {
        chips.push((format!("{} stopped early", plural(r.pruned_episodes, "conversation")), "neutral"));
    }

    let failures = failed_eps.iter().filter(|e| ended(e) == Ended::Failed).count();
    let rec = recommendation(ctx, failures, failed_eps.len() - failures);

    h.push_str("<section class=\"card outcome\" aria-label=\"Outcome\">\n<div class=\"outcome-grid\">\n<div class=\"outcome-main\">\n");
    let _ = writeln!(
        h,
        "<span class=\"pill pill-{}\">{}{}</span>\n<h2 class=\"headline\">{}</h2>",
        pill.tone,
        pill_icon(pill.tone),
        pill.text,
        esc(&headline)
    );
    if !sentence.is_empty() {
        let _ = writeln!(h, "<p class=\"lede\">{}</p>", esc(&sentence));
    }
    if !chips.is_empty() {
        h.push_str("<div class=\"chips\">");
        for (text, tone) in &chips {
            let _ = write!(h, "<span class=\"tag tag-{tone}\">{}</span>", esc(text));
        }
        h.push_str("</div>\n");
    }
    let scope = r.scope.map_or_else(|| "scope: not recorded in this report".to_string(), |scope| scope.episodes_line());
    let _ = writeln!(h, "<p class=\"meta\">Evaluation {}.</p>", esc(&scope));
    if let Some(release) = &r.release {
        let label = if r.scope.is_some() { "Release decision" } else { "Saved decision (scope not recorded)" };
        let _ = writeln!(h, "<p class=\"meta\">{label}: {}. {}</p>", release.status.words(), esc(&release.reason));
    }
    for w in &r.warnings {
        let _ = writeln!(h, "<p class=\"note note-warn\">{}</p>", esc(w));
    }
    h.push_str("</div>\n");
    if let Some(rec) = rec {
        let _ = writeln!(
            h,
            "<aside class=\"outcome-next\" aria-label=\"Next step\"><p class=\"next-title\">{}</p><p class=\"next-detail\">{}</p></aside>",
            esc(&rec.title),
            esc(&rec.detail)
        );
    }
    h.push_str("</div>\n");
    render_rate_chart(h, ctx);
    h.push_str("</section>\n");
}

fn render_rate_chart(h: &mut String, ctx: &Ctx<'_>) {
    let rows: Vec<&VariantComparison> = ctx.variants.iter().filter(|v| v.completed > 0).copied().collect();
    if rows.is_empty() {
        return;
    }
    h.push_str("<div class=\"chart\" role=\"img\" aria-label=\"Pass rate by version\">\n<p class=\"chart-title\">Pass rate</p>\n");
    for v in rows {
        let slot = ctx.slot(&v.variant_id);
        let passed = passed_count(v);
        let rate = v.pass_rate.clamp(0.0, 1.0) * 100.0;
        let _ = write!(
            h,
            "<div class=\"chart-row\"><span class=\"chart-label\" title=\"{name}\">{name}</span><span class=\"track\">",
            name = esc(&v.variant_name)
        );
        if let Some(iv) = wilson_interval(passed, v.completed) {
            let _ = write!(
                h,
                "<span class=\"range\" style=\"left:{:.2}%;width:{:.2}%;background:var(--v{})\" title=\"Likely between {} and {}\"></span>",
                iv.low * 100.0,
                (iv.high - iv.low) * 100.0,
                slot.min(5),
                pct(iv.low),
                pct(iv.high)
            );
        }
        let _ = writeln!(
            h,
            "<span class=\"dot\" style=\"left:{rate:.2}%;background:var(--v{})\"></span></span><span class=\"chart-value\">{}</span></div>",
            slot.min(5),
            pct(v.pass_rate)
        );
    }
    h.push_str("<div class=\"chart-row axis\" aria-hidden=\"true\"><span class=\"chart-label\"></span><span class=\"track ticks\">");
    for t in [0, 25, 50, 75, 100] {
        let _ = write!(h, "<span style=\"left:{t}%\">{t}%</span>");
    }
    h.push_str("</span><span class=\"chart-value\"></span></div>\n</div>\n");
}

// ---------------------------------------------------------------- what to fix

fn render_what_to_fix(h: &mut String, ctx: &Ctx<'_>) {
    struct Finding<'a> {
        label: &'a str,
        scenarios: Vec<String>,
        variants: Vec<(String, usize)>,
        count: usize,
    }
    let mut findings: Vec<Finding<'_>> = Vec::new();
    for ep in ctx.episodes {
        let mut counted: Vec<&str> = Vec::new();
        for a in ep.grade.assertions.iter().filter(|a| check_state(a) == CheckState::Failed) {
            if counted.contains(&a.label.as_str()) {
                continue;
            }
            counted.push(&a.label);
            let idx = if let Some(i) = findings.iter().position(|f| f.label == a.label) {
                i
            } else {
                findings.push(Finding { label: &a.label, scenarios: Vec::new(), variants: Vec::new(), count: 0 });
                findings.len() - 1
            };
            let f = &mut findings[idx];
            f.count += 1;
            if !f.scenarios.contains(&ep.scenario_name) {
                f.scenarios.push(ep.scenario_name.clone());
            }
            match f.variants.iter_mut().find(|(id, _)| *id == ep.variant_id) {
                Some((_, c)) => *c += 1,
                None => f.variants.push((ep.variant_id.clone(), 1)),
            }
        }
    }
    if findings.is_empty() {
        return;
    }
    findings.sort_by_key(|f| std::cmp::Reverse(f.count));
    h.push_str("<section class=\"section\" aria-labelledby=\"fix-h\">\n<h2 class=\"section-title\" id=\"fix-h\">What to fix</h2>\n<div class=\"card list\">\n");
    for f in &findings {
        let _ = write!(
            h,
            "<div class=\"finding\"><div class=\"finding-main\"><code class=\"check\">{}</code><p class=\"finding-where\">{}</p></div>",
            esc(f.label),
            esc(&format!("In {}", join_names(&f.scenarios, 3, "scenario")))
        );
        h.push_str("<div class=\"finding-count\">");
        if ctx.multi {
            let mut per_version = f.variants.clone();
            per_version.sort_by_key(|(id, _)| ctx.slot(id));
            for (id, c) in &per_version {
                let _ = write!(
                    h,
                    "<span class=\"tag tag-neutral\" title=\"{}\"><span class=\"swatch\" style=\"background:var(--v{})\"></span>{}</span>",
                    esc(&ctx.name_of(id)),
                    ctx.slot(id).min(5),
                    c
                );
            }
        }
        let _ = writeln!(
            h,
            "<span class=\"finding-total\">{}</span></div></div>",
            esc(&format!("Failed in {}", plural(f.count, "conversation")))
        );
    }
    h.push_str("</div>\n</section>\n");
}

// ---------------------------------------------------------------- scorecard

fn verdict_tag(v: &VariantComparison, scope_recorded: bool) -> (&'static str, &'static str) {
    if v.critical.is_some_and(|c| c.failed > 0) && !v.is_baseline {
        return ("Critical check failed", "bad");
    }
    if let Some(e) = &v.evidence
        && e.margin.is_some()
        && !v.pruned
    {
        return match e.release.status {
            ReleaseStatus::Approved if scope_recorded && e.release.approved() => ("Within tolerance", "ok"),
            ReleaseStatus::Approved => ("Not enough evidence", "neutral"),
            ReleaseStatus::Blocked => ("Outside tolerance", "bad"),
            ReleaseStatus::Abstained | ReleaseStatus::NotRequested => ("Not enough evidence", "neutral"),
        };
    }
    if v.pruned {
        return (
            "Stopped early",
            if matches!(v.verdict.as_str(), "PRUNED (WORSE)" | "WORSE" | "REGRESSION FAIL") { "bad" } else { "neutral" },
        );
    }
    match v.verdict.as_str() {
        "ERROR" => ("Execution error", "bad"),
        "BASELINE" => ("Baseline", "neutral"),
        _ if scope_recorded && rule_met(v) => ("Better", "ok"),
        "BETTER" => ("Leans better", "neutral"),
        "WORSE" | "REGRESSION FAIL" => ("Worse", "bad"),
        "NO REGRESSION" | "REGRESSION OK" => ("Fixed some, broke none", "warn"),
        "NOT DETECTED" | "NO DIFF" => ("No clear difference", "neutral"),
        _ => ("Not enough data", "neutral"),
    }
}

fn render_scorecard(h: &mut String, ctx: &Ctx<'_>) {
    if ctx.variants.is_empty() {
        return;
    }
    let title = if ctx.multi { "How they compare" } else { "How it did" };
    let _ = writeln!(h, "<section class=\"section\" aria-labelledby=\"score-h\">\n<h2 class=\"section-title\" id=\"score-h\">{title}</h2>");
    render_score_table(h, ctx, &ctx.variants);
    h.push_str("</section>\n");
}

fn render_sets(h: &mut String, ctx: &Ctx<'_>) {
    if ctx.report.sets.is_empty() {
        return;
    }
    h.push_str("<section class=\"section\" aria-labelledby=\"sets-h\">\n<h2 class=\"section-title\" id=\"sets-h\">Scenario sets</h2>\n");
    for set in &ctx.report.sets {
        let mut variants: Vec<&VariantComparison> = set.variants.iter().collect();
        variants.sort_by_key(|v| ctx.slot(&v.variant_id));
        let _ = writeln!(
            h,
            "<h3 class=\"set-title\">{}<span class=\"sub\">{}, {}</span></h3>",
            esc(&set.set),
            plural(set.scenarios, "scenario"),
            plural(set.clusters, "cluster")
        );
        render_score_table(h, ctx, &variants);
    }
    h.push_str("</section>\n");
}

fn render_score_table(h: &mut String, ctx: &Ctx<'_>, variants: &[&VariantComparison]) {
    score_table_head(h, ctx, variants);
    score_pass_rows(h, variants);
    score_guard_rows(h, variants);
    score_delta_rows(h, variants);
    score_evidence_rows(h, variants, ctx.report.scope.is_some());
    score_ungraded_rows(h, variants);
    score_metric_rows(h, variants);
    score_replay_rows(h, variants);
    h.push_str("</tbody></table></div>\n");
}

fn score_table_head(h: &mut String, ctx: &Ctx<'_>, variants: &[&VariantComparison]) {
    h.push_str("<div class=\"card scroll\"><table class=\"score\">\n<thead><tr><th scope=\"col\"><span class=\"sr\">Measure</span></th>");
    for v in variants {
        let slot = ctx.slot(&v.variant_id).min(5);
        let _ = write!(
            h,
            "<th scope=\"col\"><span class=\"vname\"><span class=\"swatch\" style=\"background:var(--v{slot})\"></span>{}</span>",
            esc(&v.variant_name)
        );
        if ctx.multi {
            let (text, tone) = verdict_tag(v, ctx.report.scope.is_some());
            let title_attr = v.prune_reason.as_deref().map_or_default(|r| {
                let skipped = if v.pruned_episodes > 0 {
                    format!("; {} episodes skipped; saved cost unknown", v.pruned_episodes)
                } else {
                    String::new()
                };
                format!(" title=\"{}{skipped}\"", esc(r))
            });
            let _ = write!(h, "<span class=\"tag tag-{tone}\"{title_attr}>{text}</span>");
        }
        h.push_str("</th>");
    }
    h.push_str("</tr></thead>\n<tbody>\n");
}

fn score_row(h: &mut String, measure: &str, cells: Vec<String>) {
    let _ = write!(h, "<tr><th scope=\"row\">{}</th>", esc(measure));
    for c in cells {
        let _ = write!(h, "<td>{c}</td>");
    }
    h.push_str("</tr>\n");
}

fn score_pass_rows(h: &mut String, variants: &[&VariantComparison]) {
    score_row(
        h,
        "Passed",
        variants
            .iter()
            .map(|v| {
                if v.completed == 0 {
                    "Not scored".to_string()
                } else {
                    format!("{} <span class=\"sub\">{} of {}</span>", pct(v.pass_rate), passed_count(v), v.completed)
                }
            })
            .collect(),
    );
    if variants.iter().any(|v| v.pass_all_trials_rate.is_some()) {
        score_row(
            h,
            "Passed every trial",
            variants
                .iter()
                .map(|v| match (v.pass_all_trials_rate, &v.trial_noise) {
                    (Some(pk), Some(n)) if v.completed > 0 => {
                        let clean = count_from_rate(pk, n.scenarios);
                        format!(
                            "{} <span class=\"sub\">{clean} of {} over {} trials</span>",
                            pct(pk),
                            plural(n.scenarios, "scenario"),
                            n.rate_per_trial.len()
                        )
                    }
                    (Some(pk), _) if v.completed > 0 => pct(pk),
                    _ => String::new(),
                })
                .collect(),
        );
    }
}

fn score_guard_rows(h: &mut String, variants: &[&VariantComparison]) {
    if variants.iter().any(|v| v.guards.is_some_and(|g| g.blocked_calls > 0)) {
        score_row(
            h,
            "Passed without guard block",
            variants
                .iter()
                .map(|v| {
                    if v.completed == 0 {
                        String::new()
                    } else if let Some(g) = v.guards {
                        let unassisted = passed_count(v).saturating_sub(g.passed_after_block);
                        format!("{} <span class=\"sub\">{unassisted} of {}</span>", pct(g.unassisted_pass_rate), v.completed)
                    } else {
                        "Not recorded".to_string()
                    }
                })
                .collect(),
        );
        score_row(
            h,
            "Guard blocks",
            variants
                .iter()
                .map(|v| match v.guards {
                    Some(g) if g.blocked_calls > 0 => {
                        let wrong = if g.wrongly_blocked_calls > 0 {
                            format!(", {} wrongly blocked", plural(g.wrongly_blocked_calls, "call"))
                        } else {
                            String::new()
                        };
                        format!(
                            "{} <span class=\"sub\">{} passed after block, {} failed{wrong}</span>",
                            plural(g.blocked_calls, "call"),
                            g.passed_after_block,
                            g.failed_after_block
                        )
                    }
                    Some(_) => "0".to_string(),
                    None => "Not recorded".to_string(),
                })
                .collect(),
        );
    }
}

fn score_delta_rows(h: &mut String, variants: &[&VariantComparison]) {
    if variants.iter().any(|v| v.paired_delta.is_some()) {
        score_row(
            h,
            "Change from the baseline",
            variants
                .iter()
                .map(|v| match (v.paired_delta, source_range(v)) {
                    (Some(d), Some(range)) => format!("{} <span class=\"sub\">{}</span>", points(d * 100.0), range_words(&range)),
                    (Some(d), None) => format!("{} <span class=\"sub\">no confidence range</span>", points(d * 100.0)),
                    _ => String::new(),
                })
                .collect(),
        );
    }
    if variants.iter().any(|v| v.wins + v.losses + v.ties > 0) {
        score_row(
            h,
            "Better, worse, same",
            variants
                .iter()
                .map(|v| {
                    if v.is_baseline || v.wins + v.losses + v.ties == 0 {
                        String::new()
                    } else {
                        format!("{}, {}, {}", v.wins, v.losses, v.ties)
                    }
                })
                .collect(),
        );
    }
}

fn score_evidence_rows(h: &mut String, variants: &[&VariantComparison], scope_recorded: bool) {
    if variants.iter().any(|v| v.paired.is_some()) {
        score_row(
            h,
            "Trials only the baseline passed",
            variants.iter().map(|v| if v.paired.is_some() { v.losses.to_string() } else { String::new() }).collect(),
        );
        score_row(
            h,
            "Trials only this version passed",
            variants.iter().map(|v| if v.paired.is_some() { v.wins.to_string() } else { String::new() }).collect(),
        );
        score_row(
            h,
            "Paired test",
            variants.iter().map(|v| v.paired.as_ref().map_or_default(|p| paired_test_cell(p, source_range(v).map(|r| r.level)))).collect(),
        );
    }
    if variants.iter().any(|v| v.observed.is_some()) {
        score_row(h, "Observed", variants.iter().map(|v| observed_cell(v)).collect());
    }
    if variants.iter().any(|v| v.evidence.is_some()) {
        score_row(
            h,
            "Release decision",
            variants.iter().map(|v| v.evidence.as_ref().map_or_default(|e| decision_cell(e, scope_recorded))).collect(),
        );
    }
    if variants.iter().any(|v| v.critical.is_some()) {
        score_row(h, "Critical checks", variants.iter().map(|v| v.critical.as_ref().map_or_default(critical_cell)).collect());
    }
    if variants.iter().any(|v| v.trial_noise.is_some()) {
        score_row(
            h,
            "Spread between trials",
            variants
                .iter()
                .map(|v| match &v.trial_noise {
                    Some(n) => format!(
                        "{} <span class=\"sub\">{} changed verdict, {} passed every trial</span>",
                        esc(&points_unsigned(n.spread_points)),
                        pct(n.flipped_share),
                        pct(n.all_trials_share)
                    ),
                    None => String::new(),
                })
                .collect(),
        );
    }
}

fn score_ungraded_rows(h: &mut String, variants: &[&VariantComparison]) {
    if variants.iter().any(|v| v.ungraded > 0) {
        score_row(
            h,
            "Not scored",
            variants
                .iter()
                .map(|v| {
                    if v.ungraded == 0 {
                        return "0".into();
                    }
                    let reasons = v.unscorable.map_or_default(unscorable_reasons);
                    let sub = if reasons.is_empty() { String::new() } else { format!(" <span class=\"sub\">{}</span>", esc(&reasons)) };
                    format!("<span class=\"t-warn\">{}</span>{sub}", v.ungraded)
                })
                .collect(),
        );
    }
}

fn score_metric_rows(h: &mut String, variants: &[&VariantComparison]) {
    for (idx, metric) in rsim_core::comparison::METRICS.iter().enumerate() {
        if !variants.iter().any(|v| v.metric_diffs.iter().any(|d| d.metric == *metric)) {
            continue;
        }
        let label = ["Tool calls, change", "Model calls, change", "Cost per conversation, change", "Time per turn, change"][idx];
        score_row(
            h,
            label,
            variants
                .iter()
                .map(|v| match v.metric_diffs.iter().find(|d| d.metric == *metric) {
                    Some(d) => format!(
                        "{}{} <span class=\"sub\">median {}, {} up, {} same, {} down{}</span>",
                        esc(&metric_amount(metric, d.mean_diff)),
                        match (d.ci_low, d.ci_high) {
                            (Some(lo), Some(hi)) => format!(
                                "<br><span class=\"sub\">likely {} to {}</span>",
                                esc(&metric_amount(metric, lo)),
                                esc(&metric_amount(metric, hi))
                            ),
                            _ => String::new(),
                        },
                        esc(&metric_amount(metric, d.median_diff)),
                        d.up,
                        d.same,
                        d.down,
                        if d.left_out > 0 {
                            format!(", {} without a value left out", plural(d.left_out, "scenario"))
                        } else {
                            String::new()
                        }
                    ),
                    None => String::new(),
                })
                .collect(),
        );
    }
}

fn score_replay_rows(h: &mut String, variants: &[&VariantComparison]) {
    if let Some(metrics) = variants.iter().map(|v| v.replay_metrics.as_ref()).collect::<Option<Vec<_>>>().filter(|m| !m.is_empty()) {
        score_row(h, "Same tools as recorded", metrics.iter().map(|m| pct(m.tool_set_match_rate)).collect());
        score_row(h, "Same tool order as recorded", metrics.iter().map(|m| pct(m.tool_sequence_match_rate)).collect());
        if metrics.iter().any(|m| m.args_match_rate.is_some()) {
            score_row(h, "Same tool arguments as recorded", metrics.iter().map(|m| m.args_match_rate.map_or_default(pct)).collect());
        }
    }
    if variants.iter().any(|v| v.p50_latency_ms > 0) {
        score_row(h, "Median conversation time", variants.iter().map(|v| duration_ms(v.p50_latency_ms)).collect());
    }
    if variants.iter().any(|v| v.total_cost_usd > 0.0) {
        score_row(
            h,
            "Cost",
            variants
                .iter()
                .map(|v| {
                    let per = if v.completed > 0 {
                        format!(" <span class=\"sub\">{} each</span>", usd(v.total_cost_usd / v.completed as f64))
                    } else {
                        String::new()
                    };
                    format!("{}{per}", usd(v.total_cost_usd))
                })
                .collect(),
        );
    }
}

// ---------------------------------------------------------------- conversations

fn render_conversations(h: &mut String, ctx: &Ctx<'_>) {
    if ctx.episodes.is_empty() {
        return;
    }
    let mut order: Vec<&EpisodeRecord> = ctx.episodes.iter().collect();
    order.sort_by(|a, b| {
        ended(a)
            .cmp(&ended(b))
            .then_with(|| ctx.slot(&a.variant_id).cmp(&ctx.slot(&b.variant_id)))
            .then_with(|| a.scenario_name.cmp(&b.scenario_name))
            .then_with(|| a.trial.cmp(&b.trial))
    });
    let total = order.len();
    order.truncate(MAX_LISTED_CONVERSATIONS);

    let cols = if ctx.multi { "multi" } else { "single" };
    let _ = write!(
        h,
        "<section class=\"section\" aria-labelledby=\"conv-h\">\n<h2 class=\"section-title\" id=\"conv-h\">Conversations</h2>\n<div class=\"card convs {cols}\">\n<div class=\"conv-head\" aria-hidden=\"true\"><span></span><span>Scenario</span>"
    );
    if ctx.multi {
        h.push_str("<span>Version</span>");
    }
    h.push_str("<span>Try</span><span>How it ended</span><span class=\"num\">Turns</span><span class=\"num\">Time</span></div>\n");

    let mut current_group: Option<bool> = None;
    for ep in order {
        let passed = ended(ep) == Ended::Passed;
        if current_group != Some(passed) {
            let _ = writeln!(h, "<div class=\"group\">{}</div>", if passed { "Passed" } else { "Didn\u{2019}t pass" });
            current_group = Some(passed);
        }
        render_conversation(h, ctx, ep);
    }
    if total > MAX_LISTED_CONVERSATIONS {
        let _ = writeln!(h, "<p class=\"more\">The first {MAX_LISTED_CONVERSATIONS} of {total} conversations are listed.</p>");
    }
    h.push_str("</div>\n</section>\n");
}

fn render_conversation(h: &mut String, ctx: &Ctx<'_>, ep: &EpisodeRecord) {
    let state = ended(ep);
    let (mark, cls) = match state {
        Ended::Passed => (ICON_CHECK, "t-ok"),
        Ended::Failed | Ended::Errored => (ICON_X, "t-bad"),
        Ended::NotComparable | Ended::NotScored => (ICON_MINUS, "t-warn"),
    };
    let guard_blocks = ep.tool_calls.iter().filter(|t| t.guard_blocked_by.is_some()).count();
    let _ = write!(
        h,
        "<details class=\"conv{}\"><summary><span class=\"chev\">{ICON_CHEVRON}</span><span class=\"scenario\" title=\"{name}\">{name}</span>",
        if state == Ended::Passed { "" } else { " failed" },
        name = esc(&ep.scenario_name)
    );
    if ctx.multi {
        let slot = ctx.slot(&ep.variant_id).min(5);
        let _ = write!(
            h,
            "<span class=\"version\"><span class=\"swatch\" style=\"background:var(--v{slot})\"></span><span class=\"ellipsis\">{}</span></span>",
            esc(&ctx.name_of(&ep.variant_id))
        );
    }
    let _ = write!(h, "<span class=\"num-l\">{}</span><span class=\"ended {cls}\">{mark}{}", ep.trial + 1, ended_word(state));
    if guard_blocks > 0 {
        let _ = write!(h, "<span class=\"tag tag-neutral\">{guard_blocks} blocked</span>");
    }
    let _ = writeln!(
        h,
        "</span><span class=\"num\">{}</span><span class=\"num\">{}</span></summary>\n<div class=\"conv-body\">",
        ep.turns.len(),
        duration_ms(ep.duration_ms)
    );

    if let Some(provenance) = ep.provenance.as_ref().filter(|p| p.scope != rsim_core::scope::Scope::EndToEnd) {
        let _ = writeln!(h, "<p class=\"meta\">Evaluation {}.</p>", esc(&provenance.line()));
    }
    if let Some(c) = ep.replay_coverage {
        let _ = writeln!(h, "<p class=\"meta\">{}</p>", esc(&c.description()));
    }
    if let Some(keys) =
        ep.recorded_request_replay.as_ref().filter(|r| r.first_request_matched == Some(false)).map(|r| r.differing_keys.join(", "))
    {
        let _ = writeln!(h, "<p class=\"meta\">{}</p>", esc(&format!("First request differed from the recording in: {keys}")));
    }
    if let Some(err) = ep.error.as_deref() {
        let _ = writeln!(h, "<div class=\"note note-bad\">{}</div>", esc(err));
    }
    if let Some(err) = ep.grade.scoring_error.as_deref() {
        let _ = writeln!(h, "<div class=\"note note-warn\">{}</div>", esc(&format!("Not scored: {err}")));
    }
    render_checks(h, &ep.grade.assertions);
    render_transcript(h, ep);

    if !ep.final_world_tables.is_empty() {
        let pretty = serde_json::to_string_pretty(&JsonValue::Object(ep.final_world_tables.clone())).unwrap_or_default();
        let _ = writeln!(
            h,
            "<details class=\"sub-details\"><summary>Final world state</summary><pre class=\"code\">{}</pre></details>",
            esc(&pretty)
        );
    }

    let mut facts = vec![format!("Try {}", ep.trial + 1), duration_ms(ep.duration_ms)];
    if ep.cost_usd > 0.0 {
        facts.push(format!("{} spent", usd(ep.cost_usd)));
    }
    if let Some(model) = ep.judge_model.as_deref() {
        facts.push(format!("judged by {model}"));
    }
    let _ = write!(h, "<div class=\"conv-foot\"><p class=\"faint\">{}</p>", esc(&facts.join(", ")));
    if let Some(dir) = ctx.report.run_dir.as_deref()
        && let pack = Path::new(dir).join("packs").join(ep.simpack_name())
        && SimPack::load(&pack).is_ok_and(|saved| saved.episode.run_id == ctx.report.run_id && saved.episode.episode_id == ep.episode_id)
    {
        let _ = write!(
            h,
            "<p class=\"repro-label\">Replay this conversation</p><pre class=\"code repro\">{}</pre>",
            esc(&format!("rsim fork {} --turn 0", shell_quote(&pack.display().to_string())))
        );
    }
    h.push_str("</div>\n</div>\n</details>\n");
}

fn render_checks(h: &mut String, assertions: &[AssertionOutcome]) {
    if assertions.is_empty() {
        return;
    }
    h.push_str("<div class=\"block\"><p class=\"block-title\">Checks</p><ul class=\"checks\">\n");
    let mut sorted: Vec<&AssertionOutcome> = assertions.iter().collect();
    sorted.sort_by_key(|a| check_state(a));
    for a in sorted {
        let state = check_state(a);
        let (icon, cls) = match state {
            CheckState::Passed => (ICON_CHECK, "t-ok"),
            CheckState::NotScored => (ICON_MINUS, "t-warn"),
            CheckState::Failed => (ICON_X, "t-bad"),
        };
        let _ = write!(
            h,
            "<li class=\"{}\"><span class=\"{cls}\">{icon}</span><div><code class=\"check\">{}</code>{}",
            if state == CheckState::Failed { "check-failed" } else { "" },
            esc(&a.label),
            if a.critical { " <span class=\"tag tag-neutral\">Critical</span>" } else { "" }
        );
        if !a.detail.is_empty() {
            let _ = write!(h, "<p class=\"reason\">{}</p>", esc(&a.detail));
        }
        if let Some(err) = a.error.as_deref() {
            let _ = write!(h, "<p class=\"reason t-bad\">{}</p>", esc(err));
        }
        h.push_str("</div></li>\n");
    }
    h.push_str("</ul></div>\n");
}

fn render_transcript(h: &mut String, ep: &EpisodeRecord) {
    let counts: Option<Vec<usize>> = ep.turns.iter().map(|t| t.tool_call_count_after_turn).collect();
    let mut placed = 0usize;
    if ep.turns.is_empty() && ep.tool_calls.is_empty() {
        return;
    }
    h.push_str("<div class=\"block\"><p class=\"block-title\">Transcript</p><div class=\"transcript\">\n");
    for (i, t) in ep.turns.iter().enumerate() {
        if !t.user_message.is_empty() {
            let _ = writeln!(h, "<div class=\"msg user\"><div class=\"bubble\">{}</div></div>", esc(&t.user_message));
        }
        if let Some(counts) = counts.as_ref() {
            let end = counts[i].min(ep.tool_calls.len()).max(placed);
            if end > placed {
                h.push_str("<div class=\"tools\">");
                for tc in &ep.tool_calls[placed..end] {
                    render_tool_call(h, tc);
                }
                h.push_str("</div>\n");
                placed = end;
            }
        }
        let _ = writeln!(
            h,
            "<div class=\"msg agent\"><div class=\"bubble\">{}</div><p class=\"turn-meta\">{}</p></div>",
            if t.assistant_reply.is_empty() { "<span class=\"faint\">No reply</span>".to_string() } else { esc(&t.assistant_reply) },
            esc(&format!("Turn {}, {}", i + 1, duration_ms(t.turn_ms)))
        );
    }
    h.push_str("</div>");
    if placed < ep.tool_calls.len() {
        h.push_str("<p class=\"block-title\">Tool calls</p><div class=\"tools\">");
        for tc in &ep.tool_calls[placed..] {
            render_tool_call(h, tc);
        }
        h.push_str("</div>");
    }
    h.push_str("</div>\n");
}

fn render_tool_call(h: &mut String, tc: &RecordedToolCall) {
    let state = if tc.guard_blocked_by.is_some() || !tc.ok { " tool-bad" } else { "" };
    let _ = write!(
        h,
        "<details class=\"tool{state}\"><summary><span class=\"chev\">{ICON_CHEVRON}</span><code class=\"tool-name\">{}</code>",
        esc(&tc.tool)
    );
    if tc.args_matched == Some(false) {
        h.push_str("<span class=\"tag tag-warn\">Served for different arguments</span>");
    }
    match tc.replay_source {
        Some(rsim_core::intercept::ReplayAnswerSource::Static) => h.push_str("<span class=\"tag tag-neutral\">Static response</span>"),
        Some(rsim_core::intercept::ReplayAnswerSource::Miss) => h.push_str("<span class=\"tag tag-warn\">Recording miss</span>"),
        _ => {}
    }
    if let Some(guard) = tc.guard_blocked_by.as_deref() {
        let _ = write!(h, "<span class=\"tag tag-bad\">Blocked by {}</span>", esc(guard));
    } else if !tc.ok {
        h.push_str("<span class=\"tag tag-bad\">Error</span>");
    }
    for fault in tc.fault_tags() {
        let _ = write!(h, "<span class=\"tag tag-warn\">Injected {}</span>", esc(fault));
    }
    for hit in &tc.guard_shadow_hits {
        let _ = write!(h, "<span class=\"tag tag-warn\">{}</span>", esc(&format!("{hit} would block")));
    }
    h.push_str("</summary><div class=\"tool-body\">");
    if !is_empty_json(&tc.args) {
        let _ = write!(h, "<p class=\"io\">Arguments</p><pre class=\"code\">{}</pre>", esc(&pretty_json(&tc.args)));
    }
    if let Some(err) = tc.error.as_deref() {
        let _ = write!(h, "<p class=\"io\">Error</p><pre class=\"code\">{}</pre>", esc(err));
    }
    if !is_empty_json(&tc.output) {
        let _ = write!(h, "<p class=\"io\">Result</p><pre class=\"code\">{}</pre>", esc(&pretty_json(&tc.output)));
    }
    h.push_str("</div></details>");
}

// ---------------------------------------------------------------- run details

fn render_run_details(h: &mut String, ctx: &Ctx<'_>) {
    let r = ctx.report;
    let mut items: Vec<(&str, String)> = vec![("Run", r.run_id.clone())];
    items.push((
        "Search",
        match r.strategy {
            rsim_core::spec::SearchStrategy::Full => "Every conversation".to_string(),
            rsim_core::spec::SearchStrategy::EarlyStop => "Stops weak versions early".to_string(),
            rsim_core::spec::SearchStrategy::Halving => {
                "Keeps the baseline and the top-ranked candidates after the first scored trial".to_string()
            }
        },
    ));
    items.push(("Concurrency", r.concurrency.to_string()));
    if r.wall_ms > 0 {
        items.push(("Throughput", format!("{:.1} conversations per second", r.episodes_per_sec)));
    }
    if r.total_tool_calls > 0 {
        items.push(("Tool calls", format!("{} ({:.0} per second)", r.total_tool_calls, r.tool_calls_per_sec)));
    }
    if r.fork_p50_us > 0 || r.fork_p99_us > 0 {
        items.push(("World setup per conversation", format!("{} \u{b5}s median, {} \u{b5}s at p99", r.fork_p50_us, r.fork_p99_us)));
    }
    if r.proxy_p99_us > 0 {
        items.push(("Tool interception overhead", format!("{} \u{b5}s median, {} \u{b5}s at p99", r.proxy_p50_us, r.proxy_p99_us)));
    }
    if r.total_input_tokens > 0 || r.total_output_tokens > 0 {
        items.push(("Tokens", format!("{} in, {} out", thousands(r.total_input_tokens), thousands(r.total_output_tokens))));
    }
    if r.total_cache_read_tokens > 0 || r.total_cache_write_tokens > 0 {
        items.push((
            "Prompt cache",
            format!(
                "{} of input read from cache ({} read, {} written)",
                pct1(r.cache_read_ratio),
                thousands(r.total_cache_read_tokens),
                thousands(r.total_cache_write_tokens)
            ),
        ));
    }
    if r.cache_hits > 0 {
        items.push(("Reused conversations", format!("{} from an earlier run", r.cache_hits)));
    }
    let judge_total = r.judge_cache_hits + r.judge_cache_misses;
    if r.judge_cache_hits > 0 {
        items.push(("Reused judge results", format!("{} of {}", r.judge_cache_hits, judge_total)));
    }
    if let Some(rb) = r.recorded_baseline.as_ref() {
        let mut parts = vec![plural(rb.seed_count, "recorded conversation")];
        if let Some(c) = rb.mean_cost_usd {
            parts.push(format!("{} average cost", usd(c)));
        }
        if let Some(l) = rb.mean_latency_ms {
            parts.push(format!("{} average time", duration_ms(l)));
        }
        parts.push(format!("{:.1} tool calls on average", rb.mean_tool_count));
        items.push(("Recorded baseline", parts.join(", ")));
    }
    if let Some(release) = &r.release {
        items.push(("Release rule", format!("{}. {}", release.method, release.assumptions.join(" "))));
    }
    if let Some(dir) = r.run_dir.as_deref() {
        items.push(("Files", dir.to_string()));
    }
    h.push_str("<details class=\"card run-details\"><summary><span class=\"chev\">");
    h.push_str(ICON_CHEVRON);
    h.push_str("</span>Run details</summary>\n<dl class=\"facts\">\n");
    for (k, v) in items {
        let _ = write!(h, "<div><dt>{}</dt><dd>{}</dd></div>", esc(k), esc(&v));
    }
    h.push_str("</dl>\n</details>\n");
}

// ---------------------------------------------------------------- helpers

fn observed_cell(v: &VariantComparison) -> String {
    let Some(arm) = v.observed else {
        return String::new();
    };
    let head = format!(
        "{} of {} scored <span class=\"sub\">{} fresh, {} reused{}</span>",
        arm.scored,
        plural(arm.scheduled, "conversation"),
        arm.fresh,
        arm.reused,
        arm.gaps().map_or_default(|gaps| format!(", {gaps}"))
    );
    let Some(o) = v.evidence.as_ref().and_then(|e| e.observed.as_ref()) else {
        return format!(
            "{head}<br><span class=\"sub\">{}, {}</span>",
            plural(arm.independent_sources, "independent source"),
            plural(arm.scenarios, "scenario")
        );
    };
    let missing = missing_line(o).map_or_default(|line| format!("<br><span class=\"sub\">{}</span>", esc(&line)));
    let Some(sources) = o.sources else {
        return format!("{head}<br>Independent sources unknown{missing}");
    };
    let scheduled = o.scheduled_pairs.map_or_else(|| "schedule unknown".to_string(), |n| format!("of {n} scheduled"));
    let reuse = match (o.fresh_pairs, o.reused_pairs) {
        (Some(fresh), Some(reused)) => format!("{fresh} fresh, {reused} reused"),
        _ => "fresh or reused unknown".to_string(),
    };
    let scope = o.scope_pairs.filter(|pairs| !pairs.all_end_to_end()).map_or_default(|pairs| format!("; {}", pairs.pairs_words()));
    format!(
        "{head}<br><span class=\"sub\">{} {scheduled} with the baseline ({reuse}{scope})</span><br><span class=\"sub\">{}, {}: {} improved on every pair, {} harmed</span>{missing}",
        plural(o.comparable_pairs, "comparable pair"),
        plural(sources.total, "independent source"),
        plural(o.scenarios, "scenario"),
        sources.all_wins,
        sources.any_loss
    )
}

fn decision_cell(e: &Evidence, scope_recorded: bool) -> String {
    let head = match e.release.status {
        ReleaseStatus::Approved if !scope_recorded || !e.release.approved() => "No approval",
        ReleaseStatus::Approved => "<span class=\"t-ok\">Approved</span>",
        ReleaseStatus::Blocked => "<span class=\"t-bad\">Blocked</span>",
        ReleaseStatus::Abstained => "<span class=\"t-warn\">Not enough evidence</span>",
        ReleaseStatus::NotRequested => "Not requested",
    };
    let interval = match e.interval {
        Some(i) => format!(
            "source mean at worst {:+.2} and at best {:+.2} points ({}% confidence for each bound, {}% for both) over {}; \
             half-width {}, at least {} however many trials are added",
            i.low * 100.0,
            i.high * 100.0,
            percent(i.bound_confidence()),
            percent(i.nominal_confidence),
            plural(e.clusters, "independent source"),
            points_unsigned(e.detectable_difference * 100.0),
            points_unsigned(e.trial_floor * 100.0)
        ),
        None => format!("no confidence interval from {} in this design", plural(e.clusters, "independent source")),
    };
    format!(
        "{head} <span class=\"sub\">needs {}</span><br><span class=\"sub\">{}</span><br><span class=\"sub\">{}</span>",
        esc(&contract_words(e.margin)),
        esc(&e.release.reason),
        esc(&interval)
    )
}

fn critical_cell(c: &CriticalChecks) -> String {
    match c.failure_rate_upper {
        Some(upper) => format!(
            "<span class=\"t-ok\">Passed</span> <span class=\"sub\">in all {}; the share of independent sources with a failure could still be up to {}</span>",
            plural(c.episodes, "conversation"),
            pct1(upper)
        ),
        None => {
            format!("<span class=\"t-bad\">Failed</span> <span class=\"sub\">{} of {}</span>", c.failed, plural(c.episodes, "conversation"))
        }
    }
}

fn paired_test_cell(p: &PairedTest, level: Option<f64>) -> String {
    let head = match (p.mcnemar_p, p.conclusion) {
        (None, _) => format!("No conclusion <span class=\"sub\">fewer than {MIN_DISCORDANT_PAIRS_FOR_TEST} clusters that changed</span>"),
        (Some(pv), PairedConclusion::CandidateBetter) => format!("Leans better <span class=\"sub\">p = {pv:.3}</span>"),
        (Some(pv), PairedConclusion::BaselineBetter) => format!("Leans worse <span class=\"sub\">p = {pv:.3}</span>"),
        (Some(pv), _) => format!("Not detected <span class=\"sub\">p = {pv:.3}</span>"),
    };
    let head = format!(
        "{head}<br><span class=\"sub\">clusters: {} only this version, {} only the baseline</span>",
        p.candidate_only_clusters, p.baseline_only_clusters
    );
    match (p.cluster_ci_low, p.cluster_ci_high, level) {
        (Some(lo), Some(hi), Some(level)) => format!(
            "{head}<br><span class=\"sub\">source mean {}% confidence range {} to {} over {}</span>",
            percent(level),
            signed_num(lo * 100.0),
            signed_num(hi * 100.0),
            plural(p.clusters, "cluster")
        ),
        _ => head,
    }
}

fn unscorable_reasons(u: Unscorable) -> String {
    [(u.ungraded, "no grading"), (u.scoring_failed, "scoring failed"), (u.not_comparable, "not comparable"), (u.errored, "errored")]
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, why)| format!("{n} {why}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn points_unsigned(p: f64) -> String {
    match p {
        1.0 => "1 point".into(),
        _ => format!("{p:.2} points"),
    }
}

fn metric_amount(metric: &str, v: f64) -> String {
    let scale = match metric {
        "cost_usd" => 10_000.0,
        "latency_ms_per_turn" => 1.0,
        _ => 10.0,
    };
    let v = (v * scale).round() / scale;
    let sign = if v > 0.0 {
        "+"
    } else if v < 0.0 {
        "\u{2212}"
    } else {
        ""
    };
    match metric {
        "cost_usd" => format!("{sign}{}", usd(v.abs())),
        "latency_ms_per_turn" => format!("{sign}{}", duration_ms(v.abs() as u64)),
        _ => format!("{sign}{:.1}", v.abs()),
    }
}

/// HTML-escape text from a run (replies, tool arguments, names, paths) for element and attribute context.
#[must_use]
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn shell_quote(s: &str) -> String {
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+:@".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn pretty_json(v: &JsonValue) -> String {
    match v {
        JsonValue::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    }
}

fn is_empty_json(v: &JsonValue) -> bool {
    match v {
        JsonValue::Null => true,
        JsonValue::Object(m) => m.is_empty(),
        JsonValue::Array(a) => a.is_empty(),
        JsonValue::String(s) => s.is_empty(),
        _ => false,
    }
}

fn pct(f: f64) -> String {
    format!("{:.0}%", f * 100.0)
}

fn pct1(f: f64) -> String {
    let v = f * 100.0;
    if (v - v.round()).abs() < 0.05 { format!("{v:.0}%") } else { format!("{v:.1}%") }
}

fn signed_num(p: f64) -> String {
    let r = p.round();
    if r > 0.0 {
        format!("+{r:.0}")
    } else if r < 0.0 {
        format!("\u{2212}{:.0}", -r)
    } else {
        "0".into()
    }
}

fn points(p: f64) -> String {
    let n = signed_num(p);
    if n == "+1" || n == "\u{2212}1" { format!("{n} point") } else { format!("{n} points") }
}

fn usd(v: f64) -> String {
    if v <= 0.0 {
        "$0".into()
    } else if v >= 0.995 {
        format!("${v:.2}")
    } else if v >= 0.01 {
        format!("${v:.3}")
    } else {
        format!("${v:.4}")
    }
}

fn spend(v: f64) -> String {
    if v > 0.0 && v < 0.005 { "under $0.01".into() } else { format!("${v:.2}") }
}

fn duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        format!("{:.1} s", ms as f64 / 1000.0)
    } else {
        let secs = ms / 1000;
        format!("{} min {} s", secs / 60, secs % 60)
    }
}

fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 { format!("1 {word}") } else { format!("{n} {word}s") }
}

fn join_names(names: &[String], max: usize, noun: &str) -> String {
    let shown: Vec<&str> = names.iter().take(max).map(String::as_str).collect();
    let rest = names.len().saturating_sub(max);
    let mut parts: Vec<String> = shown.iter().map(std::string::ToString::to_string).collect();
    if rest > 0 {
        parts.push(format!("{} more", plural(rest, noun)));
    }
    match parts.len() {
        0 => String::new(),
        1 => parts.remove(0),
        _ => {
            let last = parts.pop().unwrap_or_default();
            format!("{} and {last}", parts.join(", "))
        }
    }
}

fn pill_icon(tone: &str) -> &'static str {
    match tone {
        "ok" => ICON_CHECK,
        "bad" => ICON_X,
        "warn" => ICON_ALERT,
        _ => ICON_MINUS,
    }
}

const ICON_CHECK: &str = "<svg class=\"i\" viewBox=\"0 0 16 16\" aria-hidden=\"true\"><path d=\"M3.5 8.5l3 3 6-7\"/></svg>";
const ICON_X: &str = "<svg class=\"i\" viewBox=\"0 0 16 16\" aria-hidden=\"true\"><path d=\"M4.5 4.5l7 7M11.5 4.5l-7 7\"/></svg>";
const ICON_MINUS: &str = "<svg class=\"i\" viewBox=\"0 0 16 16\" aria-hidden=\"true\"><path d=\"M4 8h8\"/></svg>";
const ICON_ALERT: &str =
    "<svg class=\"i\" viewBox=\"0 0 16 16\" aria-hidden=\"true\"><path d=\"M8 2.5l6 11H2z M8 6.5v3 M8 11.5v.01\"/></svg>";
const ICON_CHEVRON: &str = "<svg class=\"i\" viewBox=\"0 0 16 16\" aria-hidden=\"true\"><path d=\"M6 4l4 4-4 4\"/></svg>";

const CSS: &str = r#"
:root{
  --bg:#fafafa;--card:#fff;--ink:#171717;--muted:#666;--faint:#707070;
  --border:#ebebeb;--soft:#f2f2f2;--strong:#d4d4d4;--fill:#f5f5f5;--well:#fafafa;
  --ok:#15803d;--ok-tint:#f0fdf4;--bad:#cd2b31;--bad-tint:#fff0f0;--bad-row:#fff7f7;
  --warn:#a35200;--warn-tint:#fff7e6;--user:#171717;--user-ink:#fff;
  --v0:#8f8f8f;--v1:#006bff;--v2:#e0922f;--v3:#3e9b6a;--v4:#c2417a;--v5:#2a8fa6;
  --sans:"Geist","Geist Variable",-apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,"Helvetica Neue",Arial,sans-serif;
  --mono:"Geist Mono","Geist Mono Variable",ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;
  color-scheme:light dark;
}
@media (prefers-color-scheme:dark){:root{
  --bg:#000;--card:#0a0a0a;--ink:#ededed;--muted:#a1a1a1;--faint:#8f8f8f;
  --border:#262626;--soft:#1f1f1f;--strong:#3d3d3d;--fill:#1a1a1a;--well:#111;
  --ok:#3fb950;--ok-tint:#101f12;--bad:#ff6166;--bad-tint:#271415;--bad-row:#1e1111;
  --warn:#f2a93b;--warn-tint:#261d10;--user:#ededed;--user-ink:#0a0a0a;
  --v0:#8f8f8f;--v1:#3291ff;--v2:#d68a2a;--v3:#3a9264;--v4:#c84e84;--v5:#28889e;
}}
*{box-sizing:border-box}
html{-webkit-text-size-adjust:100%}
body{margin:0;background:var(--bg);color:var(--ink);font:14px/1.5 var(--sans);-webkit-font-smoothing:antialiased;-moz-osx-font-smoothing:grayscale;font-variant-numeric:tabular-nums}
.page{max-width:1080px;margin:0 auto;padding:40px 24px 72px;display:flex;flex-direction:column;gap:32px}
h1,h2,p{margin:0}
h1{font-size:24px;line-height:32px;font-weight:600;letter-spacing:-.03em}
.meta{margin-top:4px;color:var(--muted)}
.card{background:var(--card);border:1px solid var(--border);border-radius:8px}
.section{display:flex;flex-direction:column;gap:10px}
.section-title{font-size:16px;line-height:24px;font-weight:600;letter-spacing:-.01em}
.sr{position:absolute;width:1px;height:1px;overflow:hidden;clip:rect(0 0 0 0)}
.i{width:14px;height:14px;flex:none;fill:none;stroke:currentColor;stroke-width:1.75;stroke-linecap:round;stroke-linejoin:round}
.t-ok{color:var(--ok)}.t-bad{color:var(--bad)}.t-warn{color:var(--warn)}
.faint{color:var(--faint)}
.sub{color:var(--muted);font-size:13px;margin-left:4px}
.pill{display:inline-flex;align-items:center;gap:6px;height:28px;padding:0 10px;border-radius:6px;font-size:13px;font-weight:500;align-self:flex-start}
.pill-ok,.tag-ok{background:var(--ok-tint);color:var(--ok)}
.pill-bad,.tag-bad{background:var(--bad-tint);color:var(--bad)}
.pill-warn,.tag-warn{background:var(--warn-tint);color:var(--warn)}
.pill-neutral,.tag-neutral{background:var(--fill);color:var(--ink)}
.tag{display:inline-flex;align-items:center;gap:6px;height:20px;padding:0 8px;border-radius:999px;font-size:12px;font-weight:500;line-height:20px;white-space:nowrap}
.swatch{display:inline-block;width:8px;height:8px;border-radius:2px;flex:none}
.outcome-grid{display:grid;grid-template-columns:minmax(0,1fr) minmax(0,300px);padding:24px}
.outcome-main{display:flex;flex-direction:column;gap:12px;padding-right:24px}
.headline{font-size:20px;line-height:28px;font-weight:600;letter-spacing:-.02em}
.lede{color:var(--muted);max-width:640px}
.chips{display:flex;flex-wrap:wrap;gap:6px;padding-top:4px}
.outcome-next{border-left:1px solid var(--border);padding-left:24px;display:flex;flex-direction:column;gap:12px}
.next-title{font-size:16px;line-height:24px;font-weight:600;letter-spacing:-.01em}
.next-detail{color:var(--muted)}
.chart{border-top:1px solid var(--soft);padding:16px 24px 20px}
.chart-title{font-size:13px;font-weight:500;color:var(--muted);margin-bottom:4px}
.chart-row{display:flex;align-items:center;gap:12px;height:34px}
.chart-label{width:220px;flex:none;font-size:13px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
.track{position:relative;flex:1;height:34px}
.track::before{content:"";position:absolute;left:0;right:0;top:50%;height:2px;margin-top:-1px;background:var(--soft)}
.range{position:absolute;top:50%;height:2px;margin-top:-1px;border-radius:1px;opacity:.55}
.dot{position:absolute;top:50%;width:10px;height:10px;margin:-5px 0 0 -5px;border-radius:2px;box-shadow:0 0 0 2px var(--card)}
.chart-value{width:56px;flex:none;text-align:right;font-size:13px;font-weight:600}
.axis{height:18px}
.ticks::before{display:none}
.ticks span{position:absolute;top:0;transform:translateX(-50%);font-size:11px;color:var(--faint)}
.ticks span:first-child{transform:none}.ticks span:last-child{transform:translateX(-100%)}
.list{display:flex;flex-direction:column}
.finding{display:flex;align-items:center;gap:16px;padding:12px 18px;border-top:1px solid var(--soft)}
.finding:first-child{border-top:0}
.finding-main{flex:1;min-width:0;display:flex;flex-direction:column;gap:2px}
.finding-where{color:var(--muted);font-size:13px}
.finding-count{display:flex;align-items:center;gap:6px;flex-wrap:wrap;justify-content:flex-end}
.finding-total{font-size:13px;color:var(--bad);font-weight:500;white-space:nowrap}
code,.code{font-family:var(--mono);font-size:12.5px}
.check{word-break:break-word}
.scroll{overflow-x:auto}
table.score{width:100%;border-collapse:collapse;font-size:14px}
.score th,.score td{padding:12px;text-align:left;vertical-align:baseline}
.score thead th{font-weight:400;color:var(--muted);font-size:13px;vertical-align:bottom}
.score thead th .tag{margin-top:6px}
.score th:first-child{padding-left:18px;width:240px}
.score tbody th{font-weight:400;color:var(--muted)}
.score tbody tr{border-top:1px solid var(--soft)}
.vname{display:flex;align-items:center;gap:8px;color:var(--ink);font-weight:500;margin-bottom:2px}
.score thead th{white-space:normal}
.score thead th>.tag{display:inline-flex}
.facts{display:grid;grid-template-columns:repeat(auto-fill,minmax(240px,1fr));gap:16px 24px;margin:0;padding:18px}
.facts dt{font-size:13px;color:var(--muted)}
.facts dd{margin:2px 0 0;word-break:break-word}
details>summary{list-style:none;cursor:pointer}
details>summary::-webkit-details-marker{display:none}
.chev{display:inline-flex;color:var(--faint);transition:transform .12s ease}
details[open]>summary .chev{transform:rotate(90deg)}
.convs{overflow:hidden}
.conv-head,.conv>summary{display:grid;align-items:center;gap:12px;padding:0 16px}
.single .conv-head,.single .conv>summary{grid-template-columns:16px minmax(0,1fr) 40px 170px 56px 72px}
.multi .conv-head,.multi .conv>summary{grid-template-columns:16px minmax(0,1.3fr) minmax(0,1fr) 40px 170px 56px 72px}
.conv-head{height:40px;font-size:13px;font-weight:500;color:var(--muted)}
.num{text-align:right}
.group{padding:8px 16px;border-top:1px solid var(--border);background:var(--well);font-size:12px;font-weight:500;color:var(--muted)}
.conv{border-top:1px solid var(--soft)}
.conv>summary{min-height:42px;font-size:13px}
.conv>summary:hover{background:var(--well)}
.conv[open]>summary{background:var(--well)}
.conv.failed[open]>summary{background:var(--bad-row)}
.scenario,.ellipsis{white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
.version{display:flex;align-items:center;gap:8px;min-width:0}
.ended{display:inline-flex;align-items:center;gap:6px;white-space:nowrap}
.ended .tag{margin-left:2px}
.conv-body{padding:16px 20px 20px 44px;display:flex;flex-direction:column;gap:20px;border-top:1px solid var(--soft)}
.block{display:flex;flex-direction:column;gap:8px}
.block-title{font-size:13px;font-weight:500;color:var(--muted)}
.checks{list-style:none;margin:0;padding:0;display:flex;flex-direction:column;gap:8px}
.checks li{display:flex;gap:8px;align-items:flex-start}
.checks li>span{padding-top:2px}
.reason{color:var(--muted);font-size:13px;white-space:pre-wrap;word-break:break-word;margin-top:2px;max-width:760px}
.transcript{display:flex;flex-direction:column;gap:10px}
.msg{display:flex;flex-direction:column;max-width:82%}
.msg.user{align-self:flex-end;align-items:flex-end}
.msg.agent{align-self:flex-start}
.bubble{padding:10px 14px;border-radius:14px;white-space:pre-wrap;word-break:break-word;font-size:14px;line-height:1.5}
.user .bubble{background:var(--user);color:var(--user-ink);border-bottom-right-radius:4px}
.agent .bubble{background:var(--fill);border-bottom-left-radius:4px}
.turn-meta{font-size:12px;color:var(--faint);margin:4px 0 0 4px}
.tools{display:flex;flex-direction:column;gap:6px;align-self:flex-start;max-width:82%;min-width:320px}
.tool{border:1px solid var(--border);border-radius:8px;background:var(--card)}
.tool.tool-bad{border-color:var(--bad-tint);box-shadow:inset 3px 0 0 var(--bad)}
.tool>summary{display:flex;align-items:center;gap:8px;padding:6px 10px;font-size:13px;flex-wrap:wrap}
.tool-name{font-size:12.5px}
.tool-body{padding:0 12px 10px;border-top:1px solid var(--soft)}
.io{font-size:12px;color:var(--muted);margin:10px 0 4px}
pre.code{margin:0;padding:10px 12px;background:var(--well);border:1px solid var(--soft);border-radius:6px;white-space:pre-wrap;word-break:break-word;max-height:360px;overflow:auto;line-height:1.5}
.sub-details>summary{font-size:13px;color:var(--muted);font-weight:500}
.sub-details>summary::before{content:"";display:inline-block;width:0;height:0;margin:0 8px 1px 2px;border-left:5px solid currentColor;border-top:4px solid transparent;border-bottom:4px solid transparent}
.sub-details[open]>summary::before{transform:rotate(90deg)}
.sub-details>pre{margin-top:8px}
.note{padding:10px 12px;border-radius:6px;font-size:13px;white-space:pre-wrap;word-break:break-word}
.note-bad{background:var(--bad-tint);color:var(--bad)}
.note-warn{background:var(--warn-tint);color:var(--warn)}
.conv-foot{display:flex;flex-direction:column;gap:6px;padding-top:12px;border-top:1px solid var(--soft)}
.conv-foot .faint{font-size:12px}
.repro-label{font-size:12px;font-weight:500;color:var(--muted);margin-top:4px}
.repro{user-select:all}
.more{padding:12px 16px;border-top:1px solid var(--border);color:var(--muted);font-size:13px}
.run-details>summary{display:flex;align-items:center;gap:8px;padding:14px 18px;font-weight:500}
.run-details .facts{border-top:1px solid var(--soft)}
.set-title{font-size:14px;line-height:20px;font-weight:600;margin:6px 0 0}
@media screen and (max-width:760px){
  .page{padding:24px 14px 48px}
  .outcome-grid{grid-template-columns:1fr;gap:24px}
  .outcome-main{padding-right:0}
  .outcome-next{border-left:0;border-top:1px solid var(--border);padding:24px 0 0}
  .chart-label{width:110px}
  .single .conv-head,.single .conv>summary{grid-template-columns:16px minmax(0,1fr) 120px}
  .multi .conv-head,.multi .conv>summary{grid-template-columns:16px minmax(0,1fr) 120px}
  .conv-head>:nth-child(n+3):not(:nth-last-child(3)),.conv>summary>:nth-child(n+3):not(.ended){display:none}
  .conv-body{padding-left:16px}
  .msg,.tools{max-width:100%;min-width:0}
}
@media print{
  :root{--bg:#fff;--card:#fff;--ink:#000;--muted:#444;--faint:#555;--border:#ccc;--soft:#ddd;--fill:#f2f2f2;--well:#fafafa;--user:#e8e8e8;--user-ink:#000}
  body{font-size:12px}
  .page{max-width:none;padding:0;gap:20px}
  .card{break-inside:avoid-page}
  .list,.convs,.run-details{break-inside:auto}
  .section-title{break-after:avoid}
  .conv>summary,.finding,.score tr,.checks li,.msg{break-inside:avoid}
  pre.code{max-height:none;overflow:visible}
  .conv>summary:hover{background:none}
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errored_checks_are_not_scored_only_when_a_judge_scores_them() {
        let check = |label: &str, detail: &str, error: Option<&str>| AssertionOutcome {
            label: label.to_string(),
            passed: false,
            detail: detail.to_string(),
            error: error.map(str::to_string),
            cost_usd: None,
            duration_ms: None,
            critical: false,
            failed_children: Vec::new(),
        };
        let state = |a: AssertionOutcome| check_state(&a) == CheckState::NotScored;
        assert!(!state(check("world_sql(delivered)", "sql error: no such column", Some("no such column"))));
        assert!(!state(check("regex(()", "invalid regex: unclosed group", Some("unclosed group"))));
        assert!(state(check("llm_rubric(policy)", "judge unavailable", Some("judge unavailable"))));
        assert!(state(check("outcome_vs_recorded", "unscored_by_sample (sample rate=0.50)", None)));
        assert!(!state(check("llm_rubric(policy)", "score=0.40>=0.70", None)));
    }

    #[test]
    fn run_text_is_inert_in_the_static_page() {
        let hostile = "<script>alert(1)</script></details><img src=x onerror=alert(2)>\"'";
        let quoted = serde_json::to_string(hostile).unwrap();
        let parse = |template: &str| template.replace("HOSTILE", &quoted);
        let report: RunReport = serde_json::from_str(&parse(
            r#"{"run_id": "run_x", "spec_name": HOSTILE, "strategy": "full",
            "wave_cache_warming": false, "concurrency": 1, "planned_episodes": 1,
            "completed_episodes": 1, "cache_hits": 0, "pruned_episodes": 0, "wall_ms": 10,
            "world_compile_us": 0, "target_boot_ms": 0, "episodes_per_sec": 1.0,
            "total_tool_calls": 1, "total_guard_blocks": 1, "tool_calls_per_sec": 1.0,
            "fork_p50_us": 1, "fork_p99_us": 1, "proxy_p50_us": 0, "proxy_p99_us": 0,
            "total_input_tokens": 0, "total_cache_read_tokens": 0, "total_cache_write_tokens": 0,
            "total_output_tokens": 0, "cache_read_ratio": 0.0, "total_cost_usd": 0.0,
            "judge_cache_hits": 0, "judge_cache_misses": 0,
            "next_step": {"action": "KEEP_BASELINE_AND_FORK_FAILURES", "target_variant": null, "rationale": HOSTILE},
            "variants": [{"variant_id": "v", "variant_name": HOSTILE, "is_baseline": true, "completed": 1,
                "planned": 1, "pruned": false, "prune_reason": null, "pass_rate": 0.0,
                "mean_score": 0.0, "paired_delta": null, "ci_low": null, "ci_high": null,
                "wins": 0, "losses": 0, "ties": 0, "verdict": "BASELINE",
                "total_cost_usd": 0.0, "p50_latency_ms": 5}],
            "run_dir": HOSTILE, "html_report": null, "sample_failure_simpack": null}"#,
        ))
        .unwrap();
        let episode: EpisodeRecord = serde_json::from_str(&parse(
            r#"{"episode_id": "ep", "run_id": "run_x", "variant_id": "v", "variant_name": HOSTILE,
            "scenario_id": "s", "scenario_name": HOSTILE, "trial": 0, "cache_hit": false,
            "fork_us": 1, "duration_ms": 5,
            "usage": {"input_tokens": 0, "output_tokens": 0, "cache_write_tokens": 0, "cache_read_tokens": 0, "cost_microdollars": 0},
            "cost_usd": 0.0,
            "tool_calls": [{"index": 0, "tool": HOSTILE, "args": {"q": HOSTILE}, "ok": false,
                "output": HOSTILE, "error": HOSTILE, "fault_injected": HOSTILE,
                "guard_blocked_by": HOSTILE, "guard_shadow_hits": [HOSTILE], "exec_us": 1}],
            "turns": [{"turn_index": 0, "user_message": HOSTILE, "assistant_reply": HOSTILE,
                "tool_rounds": 1, "tool_call_count_after_turn": 1, "messages_after_turn": [],
                "world_snapshot_hex": "", "turn_ms": 5}],
            "final_messages": [], "final_world_tables": {"t": [{"c": HOSTILE}]},
            "grade": {"passed": false, "status": "graded", "score": 0.0, "grade_us": 1,
                "assertions": [{"label": HOSTILE, "passed": false, "detail": HOSTILE}],
                "scoring_error": HOSTILE},
            "error": HOSTILE, "proxy_overhead_us": []}"#,
        ))
        .unwrap();

        let html = render_html_report(&report, &[episode]);
        assert!(!html.contains("Replay this conversation"));
        assert!(!html.contains("--harden"));
        let lower = html.to_ascii_lowercase();
        assert!(!lower.contains("<script"), "a raw script tag reached the page");
        assert!(!lower.contains("<img"), "a raw img tag reached the page");
        assert_eq!(lower.matches("<details").count(), lower.matches("</details>").count(), "run text closed a details element");
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;&lt;/details&gt;"));
    }

    #[test]
    fn a_report_saved_without_a_release_reading_shows_no_approval() {
        let variant = |id: &str, baseline: bool, extra: &str| {
            format!(
                r#"{{"variant_id": "{id}", "variant_name": "{id}", "is_baseline": {baseline}, "completed": 24, "planned": 24,
                "pruned": false, "prune_reason": null, "pass_rate": 0.9, "mean_score": 0.9, "wins": 12, "losses": 0, "ties": 12,
                "distinct_scenarios": 24, "total_cost_usd": 0.0, "p50_latency_ms": 5{extra}}}"#
            )
        };
        let candidate = variant(
            "cand",
            false,
            r#", "paired_delta": 0.5, "ci_low": 0.2, "ci_high": 0.7, "verdict": "BETTER",
            "evidence": {"outcome": "decision_met", "difference": 0.5, "bound_low": 0.2, "bound_high": 0.7, "clusters": 12,
                "trials_per_cluster": 2.0, "var_between": 0.0, "var_within": 0.0, "detectable_difference": 0.25, "trial_floor": 0.2}"#,
        );
        let baseline = variant("base", true, r#", "paired_delta": null, "ci_low": null, "ci_high": null, "verdict": "BASELINE""#);
        let report: RunReport = serde_json::from_str(&format!(
            r#"{{"run_id": "run_old", "spec_name": "old", "strategy": "full", "wave_cache_warming": false, "concurrency": 1,
            "planned_episodes": 48, "completed_episodes": 48, "cache_hits": 0, "pruned_episodes": 0, "wall_ms": 10,
            "world_compile_us": 0, "target_boot_ms": 0, "episodes_per_sec": 1.0, "total_tool_calls": 0, "total_guard_blocks": 0,
            "tool_calls_per_sec": 0.0, "fork_p50_us": 1, "fork_p99_us": 1, "proxy_p50_us": 0, "proxy_p99_us": 0,
            "total_input_tokens": 0, "total_cache_read_tokens": 0, "total_cache_write_tokens": 0, "total_output_tokens": 0,
            "cache_read_ratio": 0.0, "total_cost_usd": 0.0, "judge_cache_hits": 0, "judge_cache_misses": 0,
            "next_step": {{"action": "SHIP_WINNER", "target_variant": "cand", "rationale": "Promote cand"}},
            "variants": [{baseline}, {candidate}], "run_dir": null, "html_report": null, "sample_failure_simpack": null}}"#
        ))
        .unwrap();
        assert!(report.release.is_none());
        let html = render_html_report(&report, &[]);
        for approving in ["Worth shipping", "Ship cand", ">Better<", ">Approved<", "Decision met"] {
            assert!(!html.contains(approving), "an unread release rule rendered as {approving:?}");
        }
        assert!(html.contains("Compare this run again") && html.contains("Leans better"), "page lacks the fail-closed wording");
        assert!(html.contains("saved without a release reading"), "page does not say why nothing is approved");
        assert!(report.scope.is_none() && html.contains("Evaluation scope: not recorded in this report."), "page guesses a scope");
    }
}
