pub(crate) use rsim_core::comparison::Palette;
use rsim_core::comparison::{
    RunDiffSummary, push_decision_lines_with_unused_styled, push_paired_lines_styled, push_sets_styled, push_variant_table_styled,
    style_critical_line, style_evidence_line, style_missing_line, style_run_release_line,
};
use rsim_core::evidence::{Outcome, missing_line, next_sentence, observed_line};
use rsim_core::pack::{EpisodeRecord, ForkMode};
use rsim_core::scheduler::RunReport;
use std::fmt::Write as _;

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
    push_variant_table_styled(&mut out, &report.variants, p);
    for v in &report.variants {
        if let Some(reason) = &v.prune_reason {
            let _ = writeln!(out, "  {}: {reason}; {} episodes skipped; saved cost unknown", p.bold(&v.variant_id), v.pruned_episodes);
        }
    }
    push_paired_lines_styled(&mut out, &report.variants, p);
    push_decision_lines_with_unused_styled(&mut out, &report.variants, report.unused_scenarios, p);
    if let Some(step) = &report.next_step
        && matches!(step.action.as_str(), "SHIP_WINNER" | "DECISION_MET" | "CONFIRM_END_TO_END")
    {
        let _ = writeln!(out, "  {} {}", p.cyan("advice:"), step.rationale);
    }
    if !report.sets.is_empty() {
        push_sets_styled(&mut out, &report.sets, p);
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
    use rsim_core::comparison::{push_decision_lines_with_unused, push_paired_lines, push_sets, push_variant_table, run_release_line};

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
            let plain = format_run_summary(&outcome.report, Palette::plain());
            let colored = format_run_summary(&outcome.report, Palette::new(true));
            assert_eq!(plain, expected, "plain summary mismatch for {fixture}");
            assert!(colored.contains("\x1b["), "expected ANSI escapes for {fixture}");
            assert_eq!(strip_ansi(&colored), expected, "stripped ANSI mismatch for {fixture}");

            if let Some(ep) = outcome.records.first() {
                let fork_plain = format_fork_summary(&ep.episode_id, 0, "FAIL", "PASS", ep, Palette::plain());
                let fork_colored = format_fork_summary(&ep.episode_id, 0, "FAIL", "PASS", ep, Palette::new(true));
                assert!(fork_colored.contains("\x1b[1;31mFAIL\x1b[0m"));
                assert!(fork_colored.contains("\x1b[1;32mPASS\x1b[0m"));
                assert_eq!(strip_ansi(&fork_colored), fork_plain);
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
