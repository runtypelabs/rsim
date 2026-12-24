use crate::evidence::failed_critical;
use crate::grader::GradeStatus;
use crate::pack::{EpisodeRecord, SimPack};
use crate::spec::RunSpec;
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub(super) struct EpisodeLog {
    run_dir: PathBuf,
    partial: PathBuf,
    staged_packs: PathBuf,
    file: Option<File>,
    written: u64,
    saved: usize,
    sample_failure: Option<String>,
    shared_pack_names: HashSet<String>,
}

// INVARIANT: the comparison ignores case, as the default file systems of macOS and Windows do.
fn cell_stem(variant: &str, scenario: &str) -> String {
    format!("{variant}_{scenario}").to_lowercase()
}

fn shared_pack_names(spec: &RunSpec) -> HashSet<String> {
    let mut uses: HashMap<String, usize> = HashMap::new();
    for variant in &spec.variants {
        for scenario in &spec.scenarios {
            *uses.entry(cell_stem(&variant.id, &scenario.id)).or_default() += 1;
        }
    }
    uses.into_iter().filter(|(_, count)| *count > 1).map(|(stem, _)| stem).collect()
}

impl EpisodeLog {
    pub(super) fn new(run_dir: &Path, run_id: &str, spec: &RunSpec) -> Self {
        Self {
            shared_pack_names: shared_pack_names(spec),
            run_dir: run_dir.to_path_buf(),
            partial: run_dir.join(format!("episodes.{run_id}.partial.jsonl")),
            staged_packs: run_dir.join(format!("packs.{run_id}.partial")),
            file: None,
            written: 0,
            saved: 0,
            sample_failure: None,
        }
    }

    pub(super) fn append(&mut self, episode: &EpisodeRecord) -> Result<()> {
        let mut line = serde_json::to_vec(episode)?;
        line.push(b'\n');
        let file = match &mut self.file {
            Some(file) => file,
            None => self.file.insert(
                OpenOptions::new()
                    .append(true)
                    .create_new(true)
                    .open(&self.partial)
                    .with_context(|| format!("create {}", self.partial.display()))?,
            ),
        };
        if let Err(error) = file.write_all(&line) {
            let _ = file.set_len(self.written);
            return Err(error).with_context(|| format!("write {}", self.partial.display()));
        }
        self.written += line.len() as u64;
        self.saved += 1;
        Ok(())
    }

    pub(super) fn save_pack(&mut self, pack: &SimPack) -> Result<()> {
        let episode = &pack.episode;
        let shared = self.shared_pack_names.contains(&cell_stem(&episode.variant_id, &episode.scenario_id));
        let name = if shared { episode.episode_simpack_name() } else { episode.simpack_name() };
        pack.save(&self.staged_packs.join(&name))?;
        let failed = episode.error.is_some()
            || episode.grade.status == GradeStatus::ScoringFailed
            || (episode.grade.status == GradeStatus::Graded && !episode.grade.passed)
            || failed_critical(&episode.grade.assertions);
        if failed && self.sample_failure.is_none() {
            self.sample_failure = Some(name);
        }
        Ok(())
    }

    pub(super) fn abandon(self, error: anyhow::Error) -> anyhow::Error {
        if self.staged_packs.is_dir() {
            let _ = fs::remove_dir_all(&self.staged_packs);
        }
        if self.saved == 0 {
            return error;
        }
        error.context(format!("saved {} completed episode(s) to {}", self.saved, self.partial.display()))
    }

    pub(super) fn publish(self) -> Result<Option<String>> {
        let episodes = self.run_dir.join("episodes.jsonl");
        if let Some(file) = self.file {
            drop(file);
            fs::rename(&self.partial, &episodes).with_context(|| format!("write {}", episodes.display()))?;
        } else {
            File::create(&episodes).with_context(|| format!("create {}", episodes.display()))?;
        }
        let packs = self.run_dir.join("packs");
        if self.staged_packs.is_dir() {
            for entry in fs::read_dir(&self.staged_packs)? {
                let entry = entry?;
                let path = packs.join(entry.file_name());
                fs::rename(entry.path(), &path).with_context(|| format!("write simpack {}", path.display()))?;
            }
            fs::remove_dir(&self.staged_packs).with_context(|| format!("remove {}", self.staged_packs.display()))?;
        }
        Ok(self.sample_failure.map(|name| packs.join(name).display().to_string()))
    }
}

pub(super) fn drop_replay_payload(episode: &mut EpisodeRecord) {
    episode.final_messages = Vec::new();
    episode.first_llm_request = None;
    for turn in &mut episode.turns {
        turn.messages_after_turn = Vec::new();
        turn.world_snapshot_hex = String::new();
    }
}
