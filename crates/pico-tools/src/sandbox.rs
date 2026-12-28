//! Exécuteur isolé des commandes de dépôt (spec §5 « Permissions et
//! isolation ») : réseau coupé, système de fichiers en lecture seule sauf le
//! worktree, environnement vidé, timeout + sortie bornée, et **fail-closed** :
//! si l'isolation n'est pas disponible, le lancement est refusé
//! (`SandboxError::Unavailable`).
//!
//! Backend v1 : bubblewrap (`bwrap`). La sonde et l'exécution partagent le
//! même chemin : mêmes briques `--ro-bind / /`, `--bind workdir workdir`,
//! `--unshare-net`, `--clearenv`, `--die-with-parent`.

use std::path::Path;

/// Configuration d'exécution isolée.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxConfig {
    pub timeout_secs: u64,
    pub max_output_bytes: usize,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            timeout_secs: 30,
            max_output_bytes: 16 * 1024,
        }
    }
}

/// Résultat de la sonde d'isolation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxProbe {
    pub available: bool,
    pub detail: String,
}

/// Sortie bornée d'une commande isolée.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxError {
    /// Isolation indisponible → l'opération doit être bloquée (fail closed).
    Unavailable(String),
    /// Workdir inexistant ou non répertoire.
    InvalidWorkdir(String),
    /// Impossible de lancer le backend.
    Spawn(String),
}

impl std::fmt::Display for SandboxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for SandboxError {}

/// Sonde : `bwrap` doit exister ET réussir un lancement trivial
/// (`--ro-bind / / --dev /dev --proc /proc --unshare-net --clearenv` + `/bin/true`).
pub fn probe_sandbox() -> SandboxProbe {
    todo!("implémenter par le sous-agent sandbox")
}

/// Lance `argv` dans `workdir` sous isolation bubblewrap :
/// - racine en lecture seule (`--ro-bind / /`), `workdir` en lecture-écriture
///   (`--bind <workdir> <workdir>`), `--dev /dev --proc /proc`,
///   `--unshare-net`, `--die-with-parent` ;
/// - `--clearenv` puis seuls PATH=/usr/bin:/bin, HOME=<workdir> et
///   `extra_env` sont posés (`--setenv k v`) ;
/// - `--chdir <workdir>` puis `-- <argv...>` ; aucun shell ;
/// - timeout dur (kill du bwrap ; ses enfants meurent avec lui) et stdout /
///   stderr bornés à `max_output_bytes`.
/// Si la sonde échoue : `SandboxError::Unavailable`.
pub fn run_isolated(
    workdir: &Path,
    argv: &[String],
    extra_env: &[(String, String)],
    config: &SandboxConfig,
) -> Result<SandboxOutput, SandboxError> {
    todo!("implémenter par le sous-agent sandbox")
}