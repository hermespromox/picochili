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
//!
//! Conventions de corruption documentées :
//! - toute ligne *complète* (terminée par `\n`) qui n'est pas un `Event` JSON
//!   valide, y compris une ligne vide intercalée, est une corruption ;
//! - la portion finale sans `\n` est un torn tail candidat, ignorée au
//!   chargement ;
//! - un journal vide n'est pas rejouable : `replay` retourne
//!   `StoreError::Corruption`.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use pico_aidv::journal;
use pico_aidv::journal::AppendOutcome;
use pico_aidv::model::{Event, MissionRecord};

use crate::error::StoreError;

/// Longueur maximale d'un identifiant de mission.
const MAX_MISSION_ID_LEN: usize = 64;

/// Validité d'un identifiant de mission pour un nom de fichier :
/// `[A-Za-z0-9_-]{1,64}`, sinon `StoreError::InvalidInput` (pas de
/// traversée de chemin).
pub fn validate_mission_id(mission_id: &str) -> Result<(), StoreError> {
    if mission_id.is_empty()
        || mission_id.len() > MAX_MISSION_ID_LEN
        || !mission_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(StoreError::InvalidInput(format!(
            "identifiant de mission invalide: {mission_id:?} (attendu [A-Za-z0-9_-]{{1,64}})"
        )));
    }
    Ok(())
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
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(root.join("missions"))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Chemin du fichier d'une mission (`<root>/missions/<id>.jsonl`).
    pub fn mission_path(&self, mission_id: &str) -> Result<PathBuf, StoreError> {
        validate_mission_id(mission_id)?;
        Ok(self
            .root
            .join("missions")
            .join(format!("{mission_id}.jsonl")))
    }

    /// Charge les événements d'une mission (fichier absent → `Ok(vec![])`).
    /// Une ligne finale incomplète est ignorée ; une ligne complète mais JSON
    /// invalide → `StoreError::Corruption`.
    pub fn load(&self, mission_id: &str) -> Result<Vec<Event>, StoreError> {
        let path = self.mission_path(mission_id)?;
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(StoreError::Io(e)),
        };

        let mut events = Vec::new();
        let mut start = 0usize;
        for (pos, &byte) in bytes.iter().enumerate() {
            // Seules les lignes terminées par `\n` sont des lignes complètes ;
            // la portion finale sans `\n` est un torn tail ignoré.
            if byte != b'\n' {
                continue;
            }
            let line = &bytes[start..pos];
            start = pos + 1;
            if line.is_empty() {
                return Err(StoreError::Corruption(format!(
                    "ligne vide dans le journal de la mission {mission_id}"
                )));
            }
            let event: Event = serde_json::from_slice(line).map_err(|e| {
                StoreError::Corruption(format!(
                    "événement JSON invalide dans le journal de la mission {mission_id}: {e}"
                ))
            })?;
            events.push(event);
        }
        Ok(events)
    }

    /// Ajoute un événement : charge, appelle `pico_aidv::journal::append_event`
    /// (idempotence `operation_id` + continuité de séquence), et si `Appended`
    /// écrit la ligne JSON + `\n` puis `sync_all`. Si `DuplicateIgnored`,
    /// n'écrit rien. Les erreurs du moteur (`AppendError`) deviennent
    /// `StoreError::Corruption` (détail lisible).
    ///
    /// Un seul écrivain par mission est supposé (l'ordonnanceur) : aucun
    /// verrou n'est pris.
    pub fn append(&self, event: Event) -> Result<AppendOutcome, StoreError> {
        let mission_id = event.mission_id.clone();
        let path = self.mission_path(&mission_id)?;
        let mut events = self.load(&mission_id)?;

        let outcome = journal::append_event(&mut events, event).map_err(|e| {
            StoreError::Corruption(format!(
                "append refusé par le moteur pour la mission {mission_id}: {e:?}"
            ))
        })?;

        match outcome {
            AppendOutcome::DuplicateIgnored => Ok(AppendOutcome::DuplicateIgnored),
            AppendOutcome::Appended => {
                // Le moteur a poussé l'événement en dernier.
                let appended = events.last().ok_or_else(|| {
                    StoreError::Corruption(format!(
                        "événement absent après append pour la mission {mission_id}"
                    ))
                })?;
                let mut line = serde_json::to_string(appended)?;
                line.push('\n');

                let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
                file.write_all(line.as_bytes())?;
                file.sync_all()?;
                Ok(AppendOutcome::Appended)
            }
        }
    }

    /// Rejoue la mission via `pico_aidv::journal::replay`. Erreur moteur →
    /// `StoreError::Corruption`.
    ///
    /// Un journal vide (fichier absent ou sans événement) est également une
    /// corruption : il n'y a rien à rejouer.
    pub fn replay(&self, mission_id: &str) -> Result<MissionRecord, StoreError> {
        let events = self.load(mission_id)?;
        if events.is_empty() {
            return Err(StoreError::Corruption(format!(
                "journal vide pour la mission {mission_id}: impossible à rejouer"
            )));
        }
        journal::replay(&events).map_err(|e| {
            StoreError::Corruption(format!(
                "rejeu impossible pour la mission {mission_id}: {e:?}"
            ))
        })
    }

    /// Tronque le fichier jusqu'à la fin du dernier événement valide complet.
    /// Retourne le rapport (0 octets si rien à réparer ; fichier absent → 0).
    ///
    /// Le préfixe conservé est le plus long préfixe de lignes complètes
    /// (terminées par `\n`) et valides (JSON `Event`). Tout ce qui suit la
    /// première ligne invalide ou incomplète est retiré.
    pub fn repair(&self, mission_id: &str) -> Result<RepairReport, StoreError> {
        let path = self.mission_path(mission_id)?;
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Ok(RepairReport {
                    events_kept: 0,
                    bytes_truncated: 0,
                })
            }
            Err(e) => return Err(StoreError::Io(e)),
        };

        let mut events_kept: u64 = 0;
        let mut kept_bytes: usize = 0;
        let mut start = 0usize;
        for (pos, &byte) in bytes.iter().enumerate() {
            if byte != b'\n' {
                continue;
            }
            let line = &bytes[start..pos];
            // Une ligne vide ou non désérialisable stoppe le préfixe valide.
            if line.is_empty() || serde_json::from_slice::<Event>(line).is_err() {
                break;
            }
            events_kept += 1;
            start = pos + 1;
            kept_bytes = start;
        }

        let total = bytes.len();
        let bytes_truncated = (total - kept_bytes) as u64;
        if kept_bytes < total {
            let file = OpenOptions::new().write(true).open(&path)?;
            file.set_len(kept_bytes as u64)?;
            file.sync_all()?;
        }
        Ok(RepairReport {
            events_kept,
            bytes_truncated,
        })
    }

    /// Identifiants des missions présentes (noms de fichiers `.jsonl`, triés).
    /// Répertoire absent → `Ok(vec![])`.
    pub fn list_missions(&self) -> Result<Vec<String>, StoreError> {
        let dir = self.root.join("missions");
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(StoreError::Io(e)),
        };

        let mut ids = Vec::new();
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                continue;
            }
            let is_file = entry.file_type().map(|t| t.is_file()).unwrap_or(false);
            if !is_file {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                ids.push(stem.to_string());
            }
        }
        ids.sort();
        Ok(ids)
    }
}