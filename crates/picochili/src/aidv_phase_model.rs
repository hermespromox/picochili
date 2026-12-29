//! Production implementation of `aidv_chat::PhaseModel`: for each phase
//! (`ask`/`itemize`/`do`/`verify`), a `DaemonTurnRunner` built with the
//! configuration whose default model has been resolved for that phase
//! (conversation override → `[aidv.models]` → default), then a single text
//! turn in the usual turn pipeline (`execute_turn_streaming` read-only,
//! on a dedicated thread).

use std::path::PathBuf;

use crate::aidv_chat::PhaseModel;
use crate::aidv_mode::{apply_phase_model_for, AidvPhase};
use crate::config::Config;
use crate::paths::RuntimePaths;
use crate::turn_runner::{DaemonTurnRunner, ReadOnlyTurnRunner};

/// Per-phase model in production (Telegram / CLI).
pub struct TurnRunnerPhaseModel {
    pub config: Config,
    pub paths: RuntimePaths,
    pub data_dir: PathBuf,
    pub owner: String,
    pub chat: String,
    /// Repository key (canonical path or label) used for overrides.
    pub repo: String,
    pub timeout_secs: u64,
}

impl TurnRunnerPhaseModel {
    pub fn new(
        config: Config,
        paths: RuntimePaths,
        data_dir: impl Into<PathBuf>,
        owner: impl Into<String>,
        chat: impl Into<String>,
        repo: impl Into<String>,
    ) -> Self {
        Self {
            config,
            paths,
            data_dir: data_dir.into(),
            owner: owner.into(),
            chat: chat.into(),
            repo: repo.into(),
            timeout_secs: 120,
        }
    }

    pub fn with_timeout(mut self, timeout_secs: u64) -> Self {
        self.timeout_secs = timeout_secs.max(1);
        self
    }
}

impl PhaseModel for TurnRunnerPhaseModel {
    fn complete(&self, phase: AidvPhase, prompt: &str) -> Result<String, String> {
        let phase_config = apply_phase_model_for(
            &self.config,
            &self.data_dir,
            &self.owner,
            &self.chat,
            &self.repo,
            phase,
        );
        let runner = DaemonTurnRunner::new(&phase_config, &self.paths, "aidv", self.timeout_secs);
        runner.run(prompt)
    }
}
