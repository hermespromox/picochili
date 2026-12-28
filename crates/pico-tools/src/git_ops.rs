//! Opérations git d'écriture typées pour le protocole AIDV (spec §5 :
//! « Ajouter les opérations Git d'écriture typées, worktrees »).
//!
//! Mêmes règles que `devtools.rs` : aucun shell, argv direct vers `git`,
//! environnement vidé (PATH, HOME=root, GIT_TERMINAL_PROMPT=0,
//! GIT_CONFIG_NOSYSTEM=1), timeout dur et sortie bornée. Aucune opération
//! destructive (`reset --hard`, `clean -fd`, force-push) n'est exposée ici.

use std::path::{Path, PathBuf};

/// Configuration d'exécution git (timeout + bornage).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitWriteConfig {
    pub timeout_secs: u64,
    pub max_output_bytes: usize,
}

impl Default for GitWriteConfig {
    fn default() -> Self {
        Self {
            timeout_secs: 30,
            max_output_bytes: 16 * 1024,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitOpError {
    /// Binaire `git` introuvable ou inutilisable.
    Unavailable,
    /// Opération refusée avant exécution (nom de branche invalide, message
    /// vide, chemin interdit…).
    Refused(String),
    /// Le répertoire n'est pas un dépôt git.
    NotARepo(PathBuf),
    /// `git` a retourné un code non nul.
    Command {
        args: Vec<String>,
        exit_code: Option<i32>,
        stderr: String,
    },
    /// Commande interrompue par le timeout.
    Timeout(Vec<String>),
}

impl std::fmt::Display for GitOpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for GitOpError {}

/// Valide un nom de branche : non vide, ≤ 200 octets, ASCII
/// `[A-Za-z0-9._/-]`, pas de `..`, pas de `//`, pas de début/fin par `/` ou
/// `.`, pas de début par `-` (un nom accueilli en argument de git ne doit
/// jamais être confondu avec une option).
pub fn validate_branch_name(name: &str) -> Result<(), GitOpError> {
    todo!("implémenter par le sous-agent gitops")
}

/// Dépôt git piloté par des opérations typées, bornées à `root`.
pub struct GitWorkspace {
    root: PathBuf,
    config: GitWriteConfig,
}

impl GitWorkspace {
    pub fn new(root: impl AsRef<Path>, config: GitWriteConfig) -> Self {
        let root = std::fs::canonicalize(root.as_ref()).unwrap_or_else(|_| root.as_ref().to_path_buf());
        Self { root, config }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Vrai si `root` est dans un dépôt git (`git rev-parse --git-dir` exit 0).
    pub fn is_repo(&self) -> bool {
        todo!("implémenter par le sous-agent gitops")
    }

    /// SHA complet (40+ hex) de HEAD.
    pub fn head_sha(&self) -> Result<String, GitOpError> {
        todo!("implémenter par le sous-agent gitops")
    }

    /// Nom de la branche courante, `None` si HEAD est détaché.
    pub fn current_branch(&self) -> Result<Option<String>, GitOpError> {
        todo!("implémenter par le sous-agent gitops")
    }

    /// Vrai si `git status --porcelain` est vide (aucune modification).
    pub fn is_clean(&self) -> Result<bool, GitOpError> {
        todo!("implémenter par le sous-agent gitops")
    }

    /// Crée une branche (`git switch -c <branch> [<start_point>]`).
    /// Refuse un nom invalide (`Refused`) ; si la branche existe déjà, git
    /// échoue → `Command`.
    pub fn create_branch(&self, branch: &str, start_point: Option<&str>) -> Result<(), GitOpError> {
        todo!("implémenter par le sous-agent gitops")
    }

    /// `git add -A` puis `git commit -m <message>` dans `root`, retourne le
    /// SHA de HEAD après commit. Refuse un message vide (`Refused`). S'il n'y
    /// a rien à committer, git échoue → `Command`.
    pub fn commit_all(&self, message: &str) -> Result<String, GitOpError> {
        todo!("implémenter par le sous-agent gitops")
    }

    /// Crée un worktree à `path` sur une nouvelle branche `branch` partant de
    /// `base` (`git worktree add -b <branch> <path> <base>` ; si `base` est
    /// `None`, depuis HEAD). Refuse un chemin déjà existant (`Refused`) et un
    /// nom de branche invalide (`Refused`).
    pub fn add_worktree(
        &self,
        path: &Path,
        branch: &str,
        base: Option<&str>,
    ) -> Result<(), GitOpError> {
        todo!("implémenter par le sous-agent gitops")
    }

    /// Supprime un worktree (`git worktree remove <path>`, sans `--force` :
    /// git refuse seul un worktree sale → `Command`).
    pub fn remove_worktree(&self, path: &Path) -> Result<(), GitOpError> {
        todo!("implémenter par le sous-agent gitops")
    }

    /// `git diff --stat <from>..<to>`, sortie texte bornée.
    pub fn diff_stat(&self, from: &str, to: &str) -> Result<String, GitOpError> {
        todo!("implémenter par le sous-agent gitops")
    }
}