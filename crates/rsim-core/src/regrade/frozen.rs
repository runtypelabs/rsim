//! Validate the saved run before any check can see a transcript.
use crate::comparison::ScenarioResult;
use crate::grader::GradeStatus;
use crate::pack::{EpisodeRecord, SimPack};
use crate::trace_replay::TraceSeedMode;
use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

#[derive(Deserialize)]
struct RunIndex {
    run_id: String,
    planned_episodes: usize,
    completed_episodes: usize,
    pruned_episodes: usize,
    variants: Vec<Variant>,
    scenario_results: Vec<ScenarioResult>,
}

#[derive(Deserialize)]
struct Variant {
    variant_id: String,
    variant_name: String,
}

fn regular_file(path: &Path) -> Result<File> {
    ensure!(path.symlink_metadata()?.is_file(), "expected a regular file, not a link or directory");
    let mut file = File::options();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut file, libc::O_NOFOLLOW);
    Ok(file.read(true).open(path)?)
}

fn validate_row(row: &ScenarioResult, record: &EpisodeRecord) -> Result<()> {
    let expected = ScenarioResult::from_record(record, row.set.clone(), row.cluster.clone());
    let latency_matches = match (row.latency_ms_per_turn, expected.latency_ms_per_turn) {
        (None, None) => true,
        (Some(a), Some(b)) => (a - b).abs() < 0.000_001,
        _ => false,
    };
    ensure!(
        row.status == expected.status
            && row.errored == expected.errored
            && row.passed == expected.passed
            && row.tool_calls == expected.tool_calls
            && row.model_calls == expected.model_calls
            && row.cost_usd == expected.cost_usd
            && latency_matches,
        "the episode does not match the saved report"
    );
    Ok(())
}

fn load_pack(dir: &Path, row: &ScenarioResult, record: &EpisodeRecord) -> Result<SimPack> {
    ensure!(record.error.is_none(), "the target failed; choose a completed episode or rerun the target");
    ensure!(record.grade.status != GradeStatus::NotComparable, "the episode was not comparable; choose a complete recording");
    let file = regular_file(&dir.join(record.simpack_name()))
        .context("missing or unreadable simpack; regrade needs the original packs saved by rsim run without --no-simpacks")?;
    let mut pack: SimPack = serde_json::from_reader(BufReader::new(file)).map_err(|_| anyhow!("invalid simpack JSON"))?;
    ensure!(pack.format_version == 2, "unsupported simpack version; use packs saved by rsim 0.4");
    ensure!(
        pack.variant.id == record.variant_id
            && pack.variant.name == record.variant_name
            && pack.scenario.id == record.scenario_id
            && pack.scenario.name == record.scenario_name
            && pack.scenario.set == row.set
            && pack.scenario.cluster_key() == row.cluster
            && pack.scenario.trace_seed.as_ref().map(|s| &s.id) == record.trace_seed_id.as_ref()
            && serde_json::to_vec(&pack.episode)? == serde_json::to_vec(record)?,
        "the simpack does not match the saved run; use the original, unmodified run directory"
    );

    if let Some(seed) = &pack.scenario.trace_seed {
        let branched = seed.mode == TraceSeedMode::Branch || (seed.mode == TraceSeedMode::HybridBranch && record.branch_decision.is_some());
        ensure!(
            (branched || (record.replay_completed && record.turns.len() > seed.recorded_follow_up_turns.len()))
                && !seed.truncated
                && !seed.recorded_tool_calls.iter().any(|call| call.truncated)
                && record.replay_coverage.is_none_or(|c| c.missed_calls == 0)
                && !matches!(
                    record.recorded_request_replay.as_ref().and_then(|r| r.stop_reason.as_deref()),
                    Some("max_tokens" | "max_tool_rounds")
                ),
            "incomplete replay; choose a complete recording"
        );
    }
    let last = record.turns.last().context("the episode has no saved turns")?;
    ensure!(
        record.final_messages == last.messages_after_turn
            && record.final_messages.last().is_some_and(|m| m["role"] == "assistant" && m["content"] == last.assistant_reply),
        "the saved episode has no complete final reply"
    );

    // WHY: regrading needs the final transcript and turn count, not a database snapshot and message history per turn.
    for turn in &mut pack.episode.turns {
        turn.world_snapshot_hex = String::new();
        turn.messages_after_turn = Vec::new();
        turn.target_state = serde_json::Value::Null;
    }
    pack.episode.first_llm_request = None;
    Ok(pack)
}

pub(super) fn load(dir: &Path, variants: &[String], scenarios: &[String]) -> Result<Vec<SimPack>> {
    let report = regular_file(&dir.join("report.json")).context("expected report.json in the saved run directory")?;
    let index: RunIndex = serde_json::from_reader(BufReader::new(report))
        .map_err(|_| anyhow!("invalid or unsupported report.json; use a complete local rsim 0.4 run"))?;
    ensure!(
        !index.run_id.trim().is_empty()
            && index.completed_episodes > 0
            && index.completed_episodes == index.scenario_results.len()
            && index.planned_episodes.checked_sub(index.pruned_episodes) == Some(index.completed_episodes),
        "incomplete saved run; the report does not account for every episode"
    );
    let mut names = HashMap::new();
    for variant in &index.variants {
        ensure!(names.insert(variant.variant_id.as_str(), variant.variant_name.as_str()).is_none(), "duplicate variant in report.json");
    }
    let mut remaining = HashMap::new();
    for row in &index.scenario_results {
        let cell = (row.variant_id.clone(), row.scenario_id.clone(), row.trial);
        ensure!(remaining.insert(cell, row).is_none(), "duplicate trial in report.json");
    }

    let packs = dir.join("packs");
    ensure!(
        packs.symlink_metadata().is_ok_and(|m| m.is_dir()),
        "expected a local packs directory; regrade needs the original simpacks saved by rsim run without --no-simpacks"
    );
    let file = regular_file(&dir.join("episodes.jsonl")).context("expected episodes.jsonl in the saved run directory")?;
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for (n, line) in BufReader::new(file).lines().enumerate() {
        let line = line?;
        let record: EpisodeRecord =
            serde_json::from_str(&line).map_err(|_| anyhow!("invalid episode on line {} of episodes.jsonl", n + 1))?;
        let cell = (record.variant_id.clone(), record.scenario_id.clone(), record.trial);
        let row = remaining.remove(&cell).context("unexpected or duplicate trial in episodes.jsonl")?;
        ensure!(
            record.run_id == index.run_id && names.get(record.variant_id.as_str()).copied() == Some(record.variant_name.as_str()),
            "the run or variant in episodes.jsonl does not match report.json"
        );
        ensure!(!record.episode_id.trim().is_empty() && seen.insert(record.episode_id.clone()), "missing or duplicate episode ID");
        validate_row(row, &record)?;
        if (variants.is_empty() || variants.contains(&record.variant_id))
            && (scenarios.is_empty() || scenarios.contains(&record.scenario_id))
        {
            out.push(load_pack(&packs, row, &record).with_context(|| format!("cannot regrade line {} of episodes.jsonl", n + 1))?);
        }
    }
    ensure!(remaining.is_empty(), "episodes.jsonl is missing episodes listed in report.json");
    for id in variants {
        ensure!(out.iter().any(|p| &p.variant.id == id), "no saved episodes for variant {id} in this selection");
    }
    for id in scenarios {
        ensure!(out.iter().any(|p| &p.scenario.id == id), "no saved episodes for scenario {id} in this selection");
    }
    out.sort_by(|a, b| (&a.variant.id, &a.scenario.id, a.episode.trial).cmp(&(&b.variant.id, &b.scenario.id, b.episode.trial)));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::fs;
    use tempfile::{TempDir, tempdir};

    fn pack(trial: usize) -> Value {
        let messages = json!([{"role":"user","content":"Why?"},{"role":"assistant","content":"private response"}]);
        json!({
            "format_version": 2, "created_at": "2026-12-11T00:00:00Z",
            "world_spec": {}, "variant": {"id":"base","name":"Base","system_prompt":"Explain."},
            "scenario":{"id":"s","name":"Case","persona":"User","goal":"Understand","opening_message":"Why?"},
            "episode": {
                "episode_id": format!("ep{trial}"), "run_id": "run1", "variant_id":"base","variant_name":"Base",
                "scenario_id":"s","scenario_name":"Case","trial":trial,"cache_hit":false,"fork_us":0,"duration_ms":1,
                "usage":crate::llm::LlmUsage::default(),"cost_usd":0.01,"target_cost_usd":0.01,
                "tool_calls":[],"proxy_overhead_us":[],
                "turns":[{"turn_index":0,"user_message":"Why?","assistant_reply":"private response","tool_rounds":0,
                    "messages_after_turn":messages,"world_snapshot_hex":"0102","turn_ms":1}],
                "final_messages": messages,"final_world_tables":{},
                "grade":{"passed":false,"status":"scoring_failed","score":0,"assertions":[],"grade_us":1}
            }
        })
    }

    fn run(packs: &[Value]) -> TempDir {
        let dir = tempdir().unwrap();
        let path = dir.path();
        fs::create_dir(path.join("packs")).unwrap();
        let mut rows = Vec::new();
        let mut lines = Vec::new();
        for pack in packs {
            let episode = &pack["episode"];
            let trial = &episode["trial"];
            rows.push(json!({"variant_id":"base","scenario_id":"s","trial":trial,"cluster":"s",
                "status":episode["grade"]["status"],"errored":!episode["error"].is_null(),"tool_calls":0,"cost_usd":0.01,"latency_ms_per_turn":1}));
            lines.push(episode.to_string());
            fs::write(path.join(format!("packs/base_s_t{trial}.simpack.json")), pack.to_string()).unwrap();
        }
        let report = json!({"run_id":"run1","completed_episodes":rows.len(),"planned_episodes":6,"pruned_episodes":6-rows.len(),
            "variants":[{"variant_id":"base","variant_name":"Base"}],"scenario_results":rows});
        fs::write(path.join("report.json"), report.to_string()).unwrap();
        fs::write(path.join("episodes.jsonl"), lines.join("\n")).unwrap();
        dir
    }

    #[test]
    fn recovers_failed_grades_in_stable_order_without_inventing_pruned_trials() {
        let dir = run(&[pack(1), pack(0)]);
        fs::write(dir.path().join("packs/base_s_t2.simpack.json"), "stale").unwrap();
        let packs = load(dir.path(), &["base".into()], &["s".into()]).unwrap();
        assert_eq!(packs.iter().map(|p| p.episode.trial).collect::<Vec<_>>(), [0, 1]);
        assert_eq!(packs[0].episode.turns[0].world_snapshot_hex, "");
        assert_eq!(packs[0].episode.final_messages[1]["content"], "private response");
        assert!(load(dir.path(), &["base".into(), "missing".into()], &[]).is_err());
        assert!(load(dir.path(), &[], &["s".into(), "missing".into()]).is_err());
    }

    #[test]
    fn rejects_missing_duplicate_stale_and_changed_episodes() {
        let dir = run(&[pack(0), pack(1)]);
        let path = dir.path();
        let file = path.join("packs/base_s_t1.simpack.json");
        let mut changed = pack(1);
        changed["episode"]["final_world_tables"] = json!({"orders": []});
        fs::write(&file, changed.to_string()).unwrap();
        assert!(load(path, &[], &[]).is_err());
        fs::write(&file, pack(0).to_string()).unwrap();
        assert!(load(path, &[], &[]).is_err());
        fs::rename(&file, path.join("moved")).unwrap();
        assert!(load(path, &[], &[]).is_err());
        fs::write(path.join("episodes.jsonl"), pack(0)["episode"].to_string()).unwrap();
        assert!(load(path, &[], &[]).is_err());
        let duplicate = run(&[pack(0), pack(0)]);
        assert!(load(duplicate.path(), &[], &[]).is_err());
        let mut other = pack(1);
        other["episode"]["episode_id"] = json!("ep0");
        assert!(load(run(&[pack(0), other]).path(), &[], &[]).is_err());
    }

    #[test]
    fn rejects_mismatched_reports_and_future_pack_formats_without_printing_input() {
        let dir = run(&[pack(0)]);
        let file = dir.path().join("report.json");
        let original: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        for (pointer, value) in [
            ("/run_id", json!("other")),
            ("/pruned_episodes", json!(0)),
            ("/scenario_results/0/cluster", json!("wrong group")),
            ("/scenario_results/0/status", json!("failed")),
            ("/scenario_results/0/tool_calls", json!(1)),
            ("/scenario_results/0/latency_ms_per_turn", json!(5)),
        ] {
            let mut forged = original.clone();
            *forged.pointer_mut(pointer).unwrap() = value;
            fs::write(&file, forged.to_string()).unwrap();
            assert!(load(dir.path(), &[], &[]).is_err(), "{pointer}");
        }
        let mut future = pack(0);
        future["format_version"] = json!(3);
        assert!(load(run(&[future]).path(), &[], &[]).is_err());

        let dir = run(&[pack(0)]);
        let mut malformed = pack(0);
        malformed["episode"]["trial"] = json!("private response");
        fs::write(dir.path().join("packs/base_s_t0.simpack.json"), malformed.to_string()).unwrap();
        let error = load(dir.path(), &[], &[]).unwrap_err();
        assert!(!format!("{error:#}").contains("private response"));
    }

    #[test]
    fn rejects_partial_replays_and_broken_targets_but_allows_ungraded_complete_tapes() {
        let mut replay = pack(0);
        replay["scenario"]["trace_seed"] = json!({"id":"seed"});
        replay["episode"]["trace_seed_id"] = json!("seed");
        replay["episode"]["grade"]["status"] = json!("ungraded");
        assert!(load(run(&[replay.clone()]).path(), &[], &[]).is_err());
        replay["episode"]["replay_completed"] = json!(true);
        load(run(&[replay.clone()]).path(), &[], &[]).unwrap();
        replay["episode"]["grade"]["status"] = json!("not_comparable");
        assert!(load(run(&[replay.clone()]).path(), &[], &[]).is_err());
        replay["episode"]["grade"]["status"] = json!("ungraded");
        replay["episode"]["error"] = json!("timeout");
        assert!(load(run(&[replay]).path(), &[], &[]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_links_even_to_a_matching_pack() {
        let dir = run(&[pack(0)]);
        let file = dir.path().join("packs/base_s_t0.simpack.json");
        let outside = dir.path().join("outside");
        fs::rename(&file, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &file).unwrap();
        assert!(load(dir.path(), &[], &[]).is_err());
    }
}
