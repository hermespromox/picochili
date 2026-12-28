//! Persistance du journal des missions AIDV (spec §4 « Reprise » et §5 :
//! `pico-store` étend son journal aux missions).
//!
//! Un fichier JSONL par mission (`<root>/missions/<mission_id>.jsonl`), une
//! ligne = un `Event` sérialisé. Chaque append est suivie d'un `sync_all`.
//! Au chargement, une ligne finale incomplète (crash pendant l'écriture, sans
//! `\n` de fin ou JSON tronqué) est traitée comme un *torn tail* : ignorée au
//! chargement et tronquée sur disque par `repair`. L'idempotence et la
//! validation d'ordre sont déléguées au moteur `pico-aidv` (`journal.rs`).
//! Un seul écrivain par mission (l'ordonnanceur) : pas de verrou en v1.

use std::path::{Path, PathBuf};

use pico_aidv::journal::AppendOutcome;
use pico_aidv::model::{Event, MissionRecord};

use crate::error::StoreError;

/// Validité d'un identifiant de mission pour un nom de fichier :
/// `[A-Za-z0-9_-]{1,64}`, sinon `StoreError::InvalidInput` (pas de
/// traversée de chemin).
pub fn validate_mission_id(mission_id: &str) -> Result<(), StoreError> {
    todo!("implémenter par le sous-agent missions")
}

/// Rapport de réparation d'un fichier de mission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairReport {
    /// Événements valides conservés.
    pub events_kept: u64,
    /// Octets retirés du fichier (torn tail / lignes invalides en fin).
    pub bytes_truncated: u64,
}

/// Journal persistant des missions AIDV.
pub struct MissionStore {
    root: PathBuf,
}

impl MissionStore {
    /// Ouvre (et crée si besoin) le répertoire racine du journal.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, StoreError> {
        todo!("implémenter par le sous-agent missions")
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Chemin du fichier d'une mission (`<root>/missions/<id>.jsonl`).
    pub fn mission_path(&self, mission_id: &str) -> Result<PathBuf, StoreError> {
        todo!("implémenter par le sous-agent missions")
    }

    /// Charge les événements d'une mission (fichier absent → `Ok(vec![])`).
    /// Une ligne finale incomplète est ignorée ; une ligne complète mais JSON
    /// invalide → `StoreError::Corruption`.
    pub fn load(&self, mission_id: &str) -> Result<Vec<Event>, StoreError> {
        todo!("implémenter par le sous-agent missions")
    }

    /// Ajoute un événement : charge, appelle `pico_aidv::journal::append_event`
    /// (idempotence `operation_id` + continuité de séquence), et si `Appended`
    /// écrit la ligne JSON + `\n` puis `sync_all`. Si `DuplicateIgnored`,
    /// n'écrit rien. Les erreurs du moteur (`AppendError`) deviennent
    /// `StoreError::Corruption` (détail lisible).
    pub fn append(&self, event: Event) -> Result<AppendOutcome, StoreError> {
        todo!("implémenter par le sous-agent missions")
    }

    /// Rejoue la mission via `pico_aidv::journal::replay`. Erreur moteur →
    /// `StoreError::Corruption`.
    pub fn replay(&self, mission_id: &str) -> Result<MissionRecord, StoreError> {
        todo!("implémenter par le sous-agent missions")
    }

    /// Tronque le fichier jusqu'à la fin du dernier événement valide complet.
    /// Retourne le rapport (0 octets si rien à réparer ; fichier absent → 0).
    pub fn repair(&self, mission_id: &str) -> Result<RepairReport, StoreError> {
        todo!("implémenter par le sous-agent missions")
    }

    /// Identifiants des missions présentes (noms de fichiers `.jsonl`, triés).
    pub fn list_missions(&self) -> Result<Vec<String>, StoreError> {
        todo!("implémenter par le sous-agent missions")
    }
}