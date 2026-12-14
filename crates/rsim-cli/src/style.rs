use rsim_core::comparison::{RunDiffSummary, RunRelease, SetSummary, conclusion_words, metric_line, run_release_line};
use rsim_core::evidence::{
    CriticalChecks, Evidence, Outcome, ReleaseStatus, critical_line, evidence_line, missing_line, next_sentence, next_sentence_with_unused,
    observed_line, percent, release_line,
};
use rsim_core::pack::{EpisodeRecord, ForkMode};
use rsim_core::scheduler::RunReport;
use rsim_core::stats::{MIN_DISCORDANT_PAIRS_FOR_TEST, PairedConclusion, VariantComparison};
use std::fmt::Write as _;
use std::io::IsTerminal as _;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Palette {
    enabled: bool,
}

impl Palette {
    pub(crate) fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    pub(crate) fn stdout() -> Self {
        Self::new(stream_enabled(std::io::stdout().is_terminal()))
    }

    pub(crate) fn stderr() -> Self {
        Self::new(stream_enabled(std::io::stderr().is_terminal()))
    }

    fn paint(self, code: &str, text: &str) -> String {
        if self.enabled && !text.is_empty() { format!("\x1b[{code}m{text}\x1b[0m") } else { text.to_string() }
    }

    pub(crate) fn bold(self, text: &str) -> String {
        self.paint("1", text)
    }

    pub(crate) fn dim(self, text: &str) -> String {
        self.paint("2", text)
    }

    pub(crate) fn green(self, text: &str) -> String {
        self.paint("32", text)
    }

    pub(crate) fn bold_green(self, text: &str) -> String {
        self.paint("1;32", text)
    }

    pub(crate) fn red(self, text: &str) -> String {
        self.paint("31", text)
    }

    pub(crate) fn bold_red(self, text: &str) -> String {
        self.paint("1;31", text)
    }

    pub(crate) fn yellow(self, text: &str) -> String {
        self.paint("33", text)
    }

    pub(crate) fn cyan(self, text: &str) -> String {
        self.paint("36", text)
    }

    pub(crate) fn bold_cyan(self, text: &str) -> String {
        self.paint("1;36", text)
    }

    fn pipe(self) -> &'static str {
        if self.enabled { "\x1b[2m│\x1b[0m" } else { "│" }
    }

    fn dim_pipes(self, text: &str) -> String {
        if self.enabled { text.replace(" │ ", " \x1b[2m│\x1b[0m ") } else { text.to_string() }
    }
}

fn stream_enabled(is_terminal: bool) -> bool {
    if let Some(force) = std::env::var_os("CLICOLOR_FORCE")
        && !force.is_empty()
        && force != "0"
    {
        return true;
    }
    if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty())
        || std::env::var_os("CLICOLOR").is_some_and(|v| v == "0")
        || std::env::var_os("TERM").is_some_and(|v| v == "dumb")
    {
        return false;
    }
    is_terminal
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max - 1).collect();
        t.push('…');
        t
    }
}

fn style_verdict(padded: &str, verdict: &str, p: Palette) -> String {
    match verdict {
        "BASELINE" => p.cyan(padded),
        "BETTER" | "NO REGRESSION" => p.bold_green(padded),
        "WORSE" | "PRUNED (WORSE)" | "REGRESSION FAIL" | "ERROR" => p.bold_red(padded),
        "INSUFFICIENT" | "NOT DETECTED" => p.yellow(padded),
        _ => padded.to_string(),
    }
}

fn style_delta_cell(padded: &str, v: &VariantComparison, source_mean: Option<f64>, p: Palette) -> String {
    if padded.trim() == "—" {
        return p.dim(padded);
    }
    if matches!(v.verdict.as_str(), "WORSE" | "PRUNED (WORSE)" | "REGRESSION FAIL") || source_mean.is_some_and(|d| d < -1e-9) {
        p.red(padded)
    } else if matches!(v.verdict.as_str(), "BETTER" | "NO REGRESSION") || source_mean.is_some_and(|d| d > 1e-9) {
        p.green(padded)
    } else {
        padded.to_string()
    }
}

fn push_styled_variant_table(out: &mut String, variants: &[VariantComparison], p: Palette) {
    let pass_label = variants
        .iter()
        .find(|v| v.pass_all_trials_rate.is_some())
        .and_then(|v| v.trial_noise.as_ref())
        .map(|n| format!("PASS^{}", n.rate_per_trial.len()));
    let width = if pass_label.is_some() { 122 } else { 112 };
    let extra_column = |value: &str| if pass_label.is_some() { format!(" {value:>9}") } else { String::new() };
    let header = format!(
        "  {:<22} {:>8} {:>10} {:>9}{} {:>26} {:>10} {:>14} {:>8}",
        "VARIANT",
        "SCORED",
        "UNSCORED",
        "PASS",
        extra_column(pass_label.as_deref().unwrap_or_default()),
        "SOURCE MEAN [RANGE]",
        "W / L / T",
        "DIRECTION",
        "COST"
    );
    let _ = writeln!(out, "{}", p.bold(&header));
    let _ = writeln!(out, "  {}", p.dim(&"─".repeat(width)));
    for v in variants {
        let done = format!("{}/{}", v.completed, v.planned);
        let unscored = match v.unscorable {
            Some(u) => format!("{} ({:.0}%)", u.total(), u.share * 100.0),
            None => v.ungraded.to_string(),
        };
        let has_unscored = v.unscorable.is_some_and(|u| u.total() > 0) || v.ungraded > 0;
        let pass = if v.completed == 0 { "—".to_string() } else { format!("{:.1}%", v.pass_rate * 100.0) };
        let pass_k = match v.pass_all_trials_rate {
            Some(pk) if v.completed > 0 => format!("{:.1}%", pk * 100.0),
            _ => "—".to_string(),
        };
        let evidence = v.evidence.as_ref();
        let source_mean = evidence.and_then(|e| e.observed.as_ref()).and_then(|o| o.source_mean);
        let ci = match (source_mean, v.ci_low, v.ci_high, evidence.and_then(Evidence::direction_confidence)) {
            (Some(d), Some(lo), Some(hi), Some(level)) => {
                format!("{:+.0}% [{}%: {:+.0}%,{:+.0}%]", d * 100.0, percent(level), lo * 100.0, hi * 100.0)
            }
            (Some(d), ..) => format!("{:+.0}% [no range]", d * 100.0),
            _ => "—".to_string(),
        };
        let wlt = if v.is_baseline { "—".to_string() } else { format!("{}/{}/{}", v.wins, v.losses, v.ties) };
        let cost = format!("${:.4}", v.total_cost_usd);

        let name_col = format!("{:<22}", truncate(&v.variant_name, 22));
        let done_col = format!("{done:>8}");
        let unscored_pad = format!("{unscored:>10}");
        let unscored_col = if has_unscored { p.yellow(&unscored_pad) } else { p.dim(&unscored_pad) };
        let pass_pad = format!("{pass:>9}");
        let pass_col = if pass == "—" { p.dim(&pass_pad) } else { pass_pad };
        let pass_k_col = if pass_label.is_some() {
            let pad = format!(" {pass_k:>9}");
            if pass_k == "—" { p.dim(&pad) } else { pad }
        } else {
            String::new()
        };
        let ci_col = style_delta_cell(&format!("{ci:>26}"), v, source_mean, p);
        let wlt_pad = format!("{wlt:>10}");
        let wlt_col = if wlt == "—" { p.dim(&wlt_pad) } else { wlt_pad };
        let verdict_col = style_verdict(&format!("{:>14}", v.verdict), &v.verdict, p);
        let cost_pad = format!("{cost:>8}");
        let cost_col = if v.total_cost_usd == 0.0 { p.dim(&cost_pad) } else { cost_pad };

        let _ = writeln!(out, "  {name_col} {done_col} {unscored_col} {pass_col}{pass_k_col} {ci_col} {wlt_col} {verdict_col} {cost_col}");
    }
    let _ = writeln!(out, "  {}", p.dim(&"─".repeat(width)));
}

fn push_styled_paired_lines(out: &mut String, variants: &[VariantComparison], p: Palette) {
    let Some(base) = variants.iter().find(|v| v.is_baseline) else {
        return;
    };
    let pipe = p.pipe();
    if let Some(n) = &base.trial_noise {
        let per_trial: Vec<String> = n.rate_per_trial.iter().map(|r| format!("{:.0}%", r * 100.0)).collect();
        let _ = writeln!(
            out,
            "  {} {} {pipe} {:.1}% pass {pipe} by trial {} {pipe} spread {:.1} pts {pipe} {:.0}% of scenarios flipped between trials {pipe} {:.0}% passed every trial",
            p.cyan("Control:"),
            p.bold(&base.variant_name),
            base.pass_rate * 100.0,
            per_trial.join(" / "),
            n.spread_points,
            n.flipped_share * 100.0,
            n.all_trials_share * 100.0
        );
    }
    for v in variants.iter().filter(|v| !v.is_baseline) {
        let Some(paired) = &v.paired else {
            continue;
        };
        let words = conclusion_words(paired.conclusion);
        let styled_words = match paired.conclusion {
            PairedConclusion::CandidateBetter => p.green(words),
            PairedConclusion::BaselineBetter => p.red(words),
            PairedConclusion::NoDifference | PairedConclusion::NoConclusion => words.to_string(),
        };
        let test = match paired.mcnemar_p {
            Some(pv) => format!("exact test p={pv:.3}: {styled_words}"),
            None => format!("no conclusion (fewer than {MIN_DISCORDANT_PAIRS_FOR_TEST} clusters that changed)"),
        };
        let level = v.evidence.as_ref().and_then(Evidence::direction_confidence);
        let interval = match (level, paired.cluster_ci_low, paired.cluster_ci_high) {
            (Some(level), Some(lo), Some(hi)) => format!(
                " {pipe} source mean {}% confidence range {:+.0}% to {:+.0}% ({} clusters)",
                percent(level),
                lo * 100.0,
                hi * 100.0,
                paired.clusters
            ),
            _ => String::new(),
        };
        let _ = writeln!(
            out,
            "  {} vs {}: trials: {} only {} passed, {} only baseline passed, {} both, {} neither {pipe} clusters: {} only {}, {} only baseline {pipe} {test}{interval}",
            p.bold(&v.variant_name),
            p.bold(&base.variant_name),
            v.wins,
            v.variant_name,
            v.losses,
            paired.both_pass,
            paired.both_fail,
            paired.candidate_only_clusters,
            v.variant_name,
            paired.baseline_only_clusters
        );
        for m in &v.metric_diffs {
            let _ = writeln!(out, "      {}", p.dim(&metric_line(m)));
        }
    }
}

fn style_evidence_line(e: &Evidence, p: Palette) -> String {
    let plain = evidence_line(e);
    if !p.enabled {
        return plain;
    }
    if let Some((head, tail)) = plain.split_once(" │ ") {
        let styled_head = match head {
            "regression" => p.bold_red(head),
            "decision met" => p.bold_green(head),
            "insufficient evidence" | "comparison only" => p.yellow(head),
            _ => head.to_string(),
        };
        format!("{styled_head} {} {}", p.pipe(), p.dim_pipes(tail))
    } else {
        plain
    }
}

fn style_release_status(status: ReleaseStatus, p: Palette) -> String {
    let words = status.words();
    match status {
        ReleaseStatus::Approved => p.bold_green(words),
        ReleaseStatus::Blocked => p.bold_red(words),
        ReleaseStatus::Abstained => p.yellow(words),
        ReleaseStatus::NotRequested => p.dim(words),
    }
}

fn style_release_line(e: &Evidence, p: Palette) -> String {
    if !p.enabled {
        return release_line(e);
    }
    format!("{} {} {} {}", p.dim("release:"), style_release_status(e.release.status, p), p.pipe(), e.release.reason)
}

fn style_run_release_line(release: &RunRelease, p: Palette) -> String {
    if !p.enabled {
        return run_release_line(release);
    }
    format!("{} {} {} {}", p.bold("release decision:"), style_release_status(release.status, p), p.pipe(), release.reason)
}

fn style_critical_line(name: &str, c: &CriticalChecks, p: Palette) -> String {
    let plain = critical_line(name, c);
    if !p.enabled {
        return plain;
    }
    let Some(rest) = plain.strip_prefix(name).and_then(|s| s.strip_prefix(": ")) else {
        return plain;
    };
    if c.failure_rate_upper.is_some() {
        if let Some((passed, bound)) = rest.split_once(" │ ") {
            format!("{}: {} {} {}", p.bold(name), p.green(passed), p.pipe(), p.dim(bound))
        } else {
            format!("{}: {}", p.bold(name), p.green(rest))
        }
    } else {
        format!("{}: {}", p.bold(name), p.bold_red(rest))
    }
}

fn style_missing_line(plain: &str, p: Palette) -> String {
    if !p.enabled {
        return plain.to_string();
    }
    if let Some(rest) = plain.strip_prefix("missing: ") {
        format!("{} {}", p.yellow("missing:"), p.dim_pipes(rest))
    } else {
        p.dim_pipes(plain)
    }
}

fn push_styled_decision_lines_with_unused(out: &mut String, variants: &[VariantComparison], unused_scenarios: usize, p: Palette) {
    let pipe = p.pipe();
    for v in variants.iter().filter(|v| v.is_baseline) {
        if let Some(observed) = &v.observed {
            let _ = writeln!(out, "  {}", p.dim(&observed.line(&v.variant_name)));
        }
    }
    for v in variants.iter().filter(|v| !v.is_baseline) {
        let Some(e) = &v.evidence else {
            let reason = if v.verdict == "ERROR" {
                format!("{} {pipe} execution or scoring failed", p.bold_red("comparison unavailable"))
            } else {
                format!("{} {pipe} no matched scored trials", p.yellow("insufficient evidence"))
            };
            let _ = writeln!(out, "  {}: {reason}", p.bold(&v.variant_name));
            continue;
        };
        let _ = writeln!(out, "  {}: {}", p.bold(&v.variant_name), style_evidence_line(e, p));
        if let Some(observed) = &e.observed {
            let _ = writeln!(out, "      {}", p.dim(&observed_line(observed)));
            if let Some(missing) = missing_line(observed) {
                let _ = writeln!(out, "      {}", style_missing_line(&missing, p));
            }
        }
        let _ = writeln!(out, "      {}", style_release_line(e, p));
        if v.critical.is_some_and(|c| c.failed > 0) {
            let _ = writeln!(out, "      {} Fix the failed critical check before collecting more evidence.", p.cyan("next:"));
        } else if let Some(next) = next_sentence_with_unused(e, unused_scenarios) {
            let _ = writeln!(out, "      {} {next}", p.cyan("next:"));
        }
    }
    for v in variants {
        if let Some(g) = &v.guards
            && g.blocked_calls > 0
        {
            let wrong_suffix = if g.wrongly_blocked_calls > 0 {
                format!(", {} wrongly blocked in {} episode(s)", g.wrongly_blocked_calls, g.wrongly_blocked_episodes)
            } else {
                String::new()
            };
            let _ = writeln!(
                out,
                "  {}: guards blocked {} tool call(s) in {} episode(s) ({} passed after block, {} failed{wrong_suffix}) {pipe} passed without a block {:.1}%",
                p.bold(&v.variant_name),
                g.blocked_calls,
                g.intervened_episodes,
                g.passed_after_block,
                g.failed_after_block,
                g.unassisted_pass_rate * 100.0
            );
        }
    }
    for v in variants {
        if let Some(c) = &v.critical {
            let _ = writeln!(out, "  {}", style_critical_line(&v.variant_name, c, p));
        }
    }
}

fn push_styled_sets(out: &mut String, sets: &[SetSummary], p: Palette) {
    let pipe = p.pipe();
    for s in sets {
        let _ =
            writeln!(out, "\n  {} {pipe} {} scenarios {pipe} {} clusters", p.bold(&format!("Set \"{}\"", s.set)), s.scenarios, s.clusters);
        push_styled_variant_table(out, &s.variants, p);
        push_styled_paired_lines(out, &s.variants, p);
        push_styled_decision_lines_with_unused(out, &s.variants, 0, p);
    }
}

pub(crate) fn format_run_summary(report: &RunReport, p: Palette) -> String {
    let mut out = String::new();
    let pipe = p.pipe();
    let _ = writeln!(
        out,
        "\n{} {} {pipe} {} episodes {} {pipe} {:.2}s {pipe} ${:.4}",
        p.bold(&format!("rsim {}", report.spec_name)),
        p.dim(&format!("({})", report.run_id)),
        report.completed_episodes,
        p.dim(&format!("({} cached, {} pruned)", report.cache_hits, report.pruned_episodes)),
        report.wall_ms as f64 / 1_000.0,
        report.total_cost_usd
    );
    push_styled_variant_table(&mut out, &report.variants, p);
    for v in &report.variants {
        if let Some(reason) = &v.prune_reason {
            let _ = writeln!(out, "  {}: {reason}; {} episodes skipped; saved cost unknown", p.bold(&v.variant_name), v.pruned_episodes);
        }
    }
    push_styled_paired_lines(&mut out, &report.variants, p);
    push_styled_decision_lines_with_unused(&mut out, &report.variants, report.unused_scenarios, p);
    if let Some(step) = &report.next_step
        && matches!(step.action.as_str(), "SHIP_WINNER" | "DECISION_MET" | "CONFIRM_END_TO_END")
    {
        let _ = writeln!(out, "  {} {}", p.cyan("advice:"), step.rationale);
    }
    if !report.sets.is_empty() {
        push_styled_sets(&mut out, &report.sets, p);
    }
    if let Some(ref rf) = report.request_fidelity {
        let _ = writeln!(out, "  First request matched the recording in {} of {} replay episodes.", rf.matched, rf.episodes);
    }
    if let Some(scope) = &report.scope {
        let _ = writeln!(out, "  {}", p.dim(&scope.episodes_line()));
    }
    if let Some(ref release) = report.release {
        let _ = writeln!(out, "  {}", style_run_release_line(release, p));
    }
    for w in &report.warnings {
        let _ = writeln!(out, "  {} {w}", p.yellow("warning:"));
    }
    if let Some(ref html) = report.html_report {
        let _ = writeln!(out, "  {} {html}", p.dim("html:"));
    }
    if let Some(ref dir) = report.run_dir {
        let _ = writeln!(out, "  {} {dir}", p.dim("out: "));
    }
    out
}

pub(crate) fn style_episode_label(label: &str, p: Palette) -> String {
    match label {
        "PASS" => p.bold_green(label),
        "FAIL" | "ERROR" => p.bold_red(label),
        "UNGRADED" | "NOT COMPARABLE" => p.yellow(label),
        _ => label.to_string(),
    }
}

pub(crate) fn format_fork_summary(
    episode_id: &str,
    turn: usize,
    orig_label: &str,
    fork_label: &str,
    forked: &EpisodeRecord,
    p: Palette,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {} {} {}{} {} {}{} {}",
        p.bold_cyan("fork"),
        p.bold(episode_id),
        p.dim(&format!("@ turn {turn}:")),
        p.dim("original="),
        style_episode_label(orig_label, p),
        p.dim("->"),
        p.dim("forked="),
        style_episode_label(fork_label, p),
        p.dim(&format!("(turns={}, tool_calls={}, cost=${:.4})", forked.turns.len(), forked.tool_calls.len(), forked.cost_usd))
    );
    if let Some(report) = &forked.fork {
        let money = |cost: Option<f64>| cost.map_or_else(|| "unknown".to_owned(), |v| format!("${v:.6}"));
        let mode = match report.mode {
            ForkMode::Reproduce => "reproduce",
            ForkMode::Resample => "resample",
            ForkMode::Counterfactual => "counterfactual",
        };
        let meta = format!(
            "{mode} seed={} prefix={} incremental={} total equivalent={} remaining episode budget={} fresh run budget={}",
            report.seed,
            money(report.prefix_cost_usd),
            money(Some(report.incremental_cost_usd)),
            money(report.total_equivalent_cost_usd),
            money(report.remaining_episode_budget_usd),
            money(Some(report.fresh_run_budget_usd))
        );
        let _ = writeln!(out, "  {}", p.dim(&meta));
        for limit in &report.limitations {
            let _ = writeln!(out, "  {} {limit}", p.yellow("limitation:"));
        }
    }
    if let Some(provenance) = &forked.provenance {
        let _ = writeln!(out, "  {}", p.dim(&provenance.line()));
    }
    out
}

pub(crate) fn format_diff_summary(summary: &RunDiffSummary, p: Palette) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {} {} vs {} {}:",
        p.bold_cyan("diff"),
        p.bold(&summary.baseline_variant),
        p.dim(&format!("({})", summary.baseline_dir)),
        p.bold(&summary.candidate_variant),
        p.dim(&format!("({})", summary.candidate_dir))
    );
    match &summary.evidence {
        Some(e) => {
            let delta = format!("{:+.1}%", summary.paired_delta * 100.0);
            let styled_delta = if summary.paired_delta < -1e-9 {
                p.red(&delta)
            } else if summary.paired_delta > 1e-9 {
                p.green(&delta)
            } else {
                delta
            };
            let _ = writeln!(
                out,
                "  {:.1}% -> {:.1}% (delta {styled_delta}, pairs={}, W/L/T={}/{}/{})",
                summary.baseline_pass_rate * 100.0,
                summary.candidate_pass_rate * 100.0,
                summary.paired_episodes,
                summary.wins,
                summary.losses,
                summary.ties
            );
            let _ = writeln!(out, "  {}", style_evidence_line(e, p));
            if let Some(observed) = &e.observed {
                let _ = writeln!(out, "      {}", p.dim(&observed_line(observed)));
                if let Some(missing) = missing_line(observed) {
                    let _ = writeln!(out, "      {}", style_missing_line(&missing, p));
                }
            }
            let _ = writeln!(out, "      {}", style_run_release_line(&summary.release, p));
            if summary.critical_failures.is_empty()
                && let Some(next) = next_sentence(e)
            {
                let _ = writeln!(out, "      {} {next}", p.cyan("next:"));
            }
        }
        None => {
            let _ =
                writeln!(out, "  {}: the two runs share no scored (scenario, trial) pair", p.yellow(Outcome::InsufficientEvidence.words()));
            if let Some(missing) = summary.missing {
                let _ = writeln!(out, "      {}", style_missing_line(&missing.line(summary.scheduled_pairs), p));
            }
            let _ = writeln!(out, "      {}", style_run_release_line(&summary.release, p));
        }
    }
    if summary.includes_reuse {
        let _ = writeln!(out, "  {}", p.yellow("reused data are not independent new evidence"));
    }
    if summary.search_only {
        let _ = writeln!(
            out,
            "  {}",
            p.yellow("exploratory or unknown design: rerun a fixed-horizon full comparison with fresh data (--no-cache) to confirm")
        );
    }
    if let Some(c) = &summary.critical {
        let _ = writeln!(out, "  {}", style_critical_line(&summary.candidate_variant, c, p));
    }
    if !summary.critical_failures.is_empty() {
        let _ = writeln!(out, "  {} {}", p.bold_red("critical failures:"), summary.critical_failures.join(", "));
    }
    if !summary.regressions.is_empty() {
        let _ = writeln!(out, "  {} {}", p.red("trials only the baseline passed:"), summary.regressions.join(", "));
    }
    if !summary.improvements.is_empty() {
        let _ = writeln!(out, "  {} {}", p.green("trials only the candidate passed:"), summary.improvements.join(", "));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsim_core::comparison::{push_decision_lines_with_unused, push_paired_lines, push_sets, push_variant_table};

    fn strip_ansi(input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        let mut chars = input.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' && chars.peek() == Some(&'[') {
                chars.next();
                for seq in chars.by_ref() {
                    if seq.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    fn plain_run_summary(report: &RunReport) -> String {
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
                let _ = writeln!(out, "  {}: {reason}; {} episodes skipped; saved cost unknown", v.variant_id, v.pruned_episodes);
            }
        }
        push_paired_lines(&mut out, &report.variants);
        push_decision_lines_with_unused(&mut out, &report.variants, report.unused_scenarios);
        if let Some(step) = &report.next_step
            && matches!(step.action.as_str(), "SHIP_WINNER" | "DECISION_MET" | "CONFIRM_END_TO_END")
        {
            let _ = writeln!(out, "  advice: {}", step.rationale);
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
            let _ = writeln!(out, "  {}", run_release_line(release));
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
        out
    }

    #[tokio::test]
    async fn colored_run_and_fork_summaries_strip_to_exact_plain_text() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let tmp = std::env::temp_dir().join(format!("rsim-style-test-{}", uuid::Uuid::new_v4()));
        for fixture in ["examples/calendar.toml", "examples/showcase.toml"] {
            let spec_path = root.join(fixture);
            let spec = rsim_core::spec::RunSpec::load(&spec_path).unwrap();
            let out_dir = tmp.join(spec.name.clone());
            let opts = rsim_core::scheduler::RunOptions {
                use_cache: false,
                save_simpacks: false,
                output_dir: out_dir,
                quiet: true,
                spec_dir: spec_path.parent().map(std::path::Path::to_path_buf),
                cancel: None,
                unused_scenarios: 0,
                causal_prefix_reuse: false,
            };
            let outcome = rsim_core::scheduler::execute_run(&spec, &opts).await.unwrap();
            let expected = plain_run_summary(&outcome.report);
            let plain = format_run_summary(&outcome.report, Palette::new(false));
            let colored = format_run_summary(&outcome.report, Palette::new(true));
            assert_eq!(plain, expected, "plain summary mismatch for {fixture}");
            assert!(colored.contains("\x1b["), "expected ANSI escapes for {fixture}");
            assert_eq!(strip_ansi(&colored), expected, "stripped ANSI mismatch for {fixture}");

            if let Some(ep) = outcome.records.first() {
                let fork_plain = format_fork_summary(&ep.episode_id, 0, "FAIL", "PASS", ep, Palette::new(false));
                let fork_colored = format_fork_summary(&ep.episode_id, 0, "FAIL", "PASS", ep, Palette::new(true));
                assert!(fork_colored.contains("\x1b[1;31mFAIL\x1b[0m"));
                assert!(fork_colored.contains("\x1b[1;32mPASS\x1b[0m"));
                assert_eq!(strip_ansi(&fork_colored), fork_plain);
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
