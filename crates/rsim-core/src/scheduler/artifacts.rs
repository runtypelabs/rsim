use crate::evidence::failed_critical;
use crate::grader::GradeStatus;
use crate::pack::{EpisodeRecord, SimPack};
use anyhow::{Context, Result};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

pub(super) struct EpisodeLog {
    run_dir: PathBuf,
    partial: PathBuf,
    staged_packs: PathBuf,
    file: Option<BufWriter<File>>,
    packs: Vec<String>,
    saved: usize,
    sample_failure: Option<String>,
}

impl EpisodeLog {
    pub(super) fn new(run_dir: &Path, run_id: &str) -> Self {
        Self {
            run_dir: run_dir.to_path_buf(),
            partial: run_dir.join(format!("episodes.{run_id}.partial.jsonl")),
            staged_packs: run_dir.join(format!("packs.{run_id}.partial")),
            file: None,
            packs: Vec::new(),
            saved: 0,
            sample_failure: None,
        }
    }

    pub(super) fn append(&mut self, episode: &EpisodeRecord) -> Result<()> {
        let file = match &mut self.file {
            Some(file) => file,
            None => self
                .file
                .insert(BufWriter::new(File::create_new(&self.partial).with_context(|| format!("create {}", self.partial.display()))?)),
        };
        serde_json::to_writer(&mut *file, episode)
            .map_err(std::io::Error::from)
            .and_then(|()| writeln!(file))
            .and_then(|()| file.flush())
            .with_context(|| format!("write {}", self.partial.display()))?;
        self.saved += 1;
        Ok(())
    }

    pub(super) fn save_pack(&mut self, pack: &SimPack) -> Result<()> {
        let episode = &pack.episode;
        let name = episode.simpack_name();
        pack.save(&self.staged_packs.join(&name))?;
        let failed = episode.error.is_some()
            || episode.grade.status == GradeStatus::ScoringFailed
            || (episode.grade.status == GradeStatus::Graded && !episode.grade.passed)
            || failed_critical(&episode.grade.assertions);
        if failed && self.sample_failure.is_none() {
            self.sample_failure = Some(name.clone());
        }
        self.packs.push(name);
        Ok(())
    }

    pub(super) fn abandon(self, error: anyhow::Error) -> anyhow::Error {
        if !self.packs.is_empty() {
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
        for name in &self.packs {
            let path = packs.join(name);
            fs::rename(self.staged_packs.join(name), &path).with_context(|| format!("write simpack {}", path.display()))?;
        }
        if !self.packs.is_empty() {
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
