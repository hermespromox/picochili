//! Implémentation de production de `aidv_chat::PhaseModel` : pour chaque phase
//! (`ask`/`itemize`/`do`/`verify`), un `DaemonTurnRunner` construit avec la
//! configuration dont le modèle par défaut a été résolu pour cette phase
//! (surcharge conversation → `[aidv.models]` → défaut), puis un tour texte
//! unique dans le pipeline de tour habituel (`execute_turn_streaming` en
//! lecture seule, sur thread dédié).

use std::path::PathBuf;

use crate::aidv_chat::PhaseModel;
use crate::aidv_mode::{AidvPhase, apply_phase_model_for};
use crate::config::Config;
use crate::paths::RuntimePaths;
use crate::turn_runner::{DaemonTurnRunner, ReadOnlyTurnRunner};

/// Modèle par phase en production (Telegram / CLI).
pub struct TurnRunnerPhaseModel {
    pub config: Config,
    pub paths: RuntimePaths,
    pub data_dir: PathBuf,
    pub owner: String,
    pub chat: String,
    /// Clé de dépôt (chemin canonique ou libellé) utilisée pour les surcharges.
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