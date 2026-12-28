//! Opérations git d'écriture typées pour le protocole AIDV (spec §5 :
//! « Ajouter les opérations Git d'écriture typées, worktrees »).
//!
//! Mêmes règles que `devtools.rs` : aucun shell, argv direct vers `git`,
//! environnement vidé (PATH, HOME=root, GIT_TERMINAL_PROMPT=0,
//! GIT_CONFIG_NOSYSTEM=1), timeout dur et sortie bornée. Aucune opération
//! destructive (`reset --hard`, `clean -fd`, force-push) n'est exposée ici.

use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::terminal::TRUNCATION_MARKER;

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
    let refuse = |message: &str| Err(GitOpError::Refused(message.to_string()));
    if name.is_empty() {
        return refuse("nom de branche vide");
    }
    if name.len() > 200 {
        return refuse("nom de branche trop long (200 octets maximum)");
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
    {
        return refuse("nom de branche : caractères autorisés [A-Za-z0-9._/-] uniquement");
    }
    if name.contains("..") {
        return refuse("nom de branche : séquence '..' interdite");
    }
    if name.contains("//") {
        return refuse("nom de branche : séquence '//' interdite");
    }
    if name.starts_with('-') {
        return refuse("nom de branche : ne peut pas commencer par '-'");
    }
    if name.starts_with('/') || name.ends_with('/') {
        return refuse("nom de branche : '/' en début ou en fin interdit");
    }
    if name.starts_with('.') || name.ends_with('.') {
        return refuse("nom de branche : '.' en début ou en fin interdit");
    }
    if name == "HEAD" {
        return refuse("nom de branche 'HEAD' réservé");
    }
    Ok(())
}

/// Refuse un argument positionnel qui pourrait être confondu avec une option
/// de `git` (vide ou commençant par `-`).
fn validate_arg_safe(label: &str, value: &str) -> Result<(), GitOpError> {
    if value.is_empty() {
        return Err(GitOpError::Refused(format!("{label} vide")));
    }
    if value.starts_with('-') {
        return Err(GitOpError::Refused(format!(
            "{label} : ne peut pas commencer par '-'"
        )));
    }
    Ok(())
}

/// Sortie bornée d'une commande git réussie.
struct GitOutput {
    stdout: String,
    #[allow(dead_code)]
    stderr: String,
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

    /// Exécute `git` en argv direct, sans shell, dans `root` avec un
    /// environnement vidé. Toute sortie non nulle est convertie en erreur ;
    /// le timeout tue uniquement l'enfant lancé ici.
    fn run_git(&self, args: &[String]) -> Result<GitOutput, GitOpError> {
        let mut command = Command::new("git");
        command
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.root.to_string_lossy().as_ref())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            // Binaire absent ou inutilisable : jamais de panique.
            Err(_) => return Err(GitOpError::Unavailable),
        };
        let cap = self.config.max_output_bytes;
        let stdout_handle = child
            .stdout
            .take()
            .map(|pipe| thread::spawn(move || read_bounded(pipe, cap)));
        let stderr_handle = child
            .stderr
            .take()
            .map(|pipe| thread::spawn(move || read_bounded(pipe, cap)));
        let timeout = Duration::from_secs(self.config.timeout_secs);
        let deadline = Instant::now() + timeout;
        let mut timed_out = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        timed_out = true;
                        let _ = child.kill();
                        break child.wait().ok();
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(GitOpError::Command {
                        args: args.to_vec(),
                        exit_code: None,
                        stderr: format!("attente de git impossible : {err}"),
                    });
                }
            }
        };
        let stdout_bytes = stdout_handle
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();
        let stderr_bytes = stderr_handle
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();
        let mut truncated = false;
        let stdout = finalize_stream(stdout_bytes, cap, &mut truncated);
        let stderr = finalize_stream(stderr_bytes, cap, &mut truncated);
        if timed_out {
            return Err(GitOpError::Timeout(args.to_vec()));
        }
        let exit_code = status.and_then(|status| status.code());
        if exit_code != Some(0) {
            return Err(GitOpError::Command {
                args: args.to_vec(),
                exit_code,
                stderr,
            });
        }
        Ok(GitOutput { stdout, stderr })
    }

    /// Vrai si `root` est dans un dépôt git (`git rev-parse --git-dir` exit 0).
    pub fn is_repo(&self) -> bool {
        let args = vec!["rev-parse".to_string(), "--git-dir".to_string()];
        self.run_git(&args).is_ok()
    }

    /// SHA complet (40+ hex) de HEAD.
    pub fn head_sha(&self) -> Result<String, GitOpError> {
        let args = vec!["rev-parse".to_string(), "HEAD".to_string()];
        match self.run_git(&args) {
            Ok(out) => {
                let sha = out.stdout.trim().to_string();
                if sha.len() >= 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                    Ok(sha)
                } else {
                    Err(GitOpError::Command {
                        args,
                        exit_code: Some(0),
                        stderr: format!("sortie inattendue de rev-parse HEAD : {sha:?}"),
                    })
                }
            }
            Err(GitOpError::Command { .. }) if !self.is_repo() => {
                Err(GitOpError::NotARepo(self.root.clone()))
            }
            Err(other) => Err(other),
        }
    }

    /// Nom de la branche courante, `None` si HEAD est détaché.
    pub fn current_branch(&self) -> Result<Option<String>, GitOpError> {
        let args = vec![
            "symbolic-ref".to_string(),
            "--short".to_string(),
            "-q".to_string(),
            "HEAD".to_string(),
        ];
        match self.run_git(&args) {
            Ok(out) => {
                let name = out.stdout.trim();
                Ok(if name.is_empty() {
                    None
                } else {
                    Some(name.to_string())
                })
            }
            // HEAD détaché : symbolic-ref sort en erreur, ce n'est pas un échec.
            Err(GitOpError::Command { .. }) => Ok(None),
            Err(other) => Err(other),
        }
    }

    /// Vrai si `git status --porcelain` est vide (aucune modification).
    pub fn is_clean(&self) -> Result<bool, GitOpError> {
        let args = vec![
            "status".to_string(),
            "--porcelain".to_string(),
        ];
        let out = self.run_git(&args)?;
        Ok(out.stdout.trim().is_empty())
    }

    /// Crée une branche (`git switch -c <branch> [<start_point>]`).
    /// Refuse un nom invalide (`Refused`) ; si la branche existe déjà, git
    /// échoue → `Command`.
    pub fn create_branch(&self, branch: &str, start_point: Option<&str>) -> Result<(), GitOpError> {
        validate_branch_name(branch)?;
        let mut args = vec![
            "switch".to_string(),
            "-c".to_string(),
            branch.to_string(),
        ];
        if let Some(start_point) = start_point {
            validate_arg_safe("point de départ", start_point)?;
            args.push(start_point.to_string());
        }
        self.run_git(&args).map(|_| ())
    }

    /// `git add -A` puis `git commit -m <message>` dans `root`, retourne le
    /// SHA de HEAD après commit. Refuse un message vide (`Refused`). S'il n'y
    /// a rien à committer, git échoue → `Command`.
    pub fn commit_all(&self, message: &str) -> Result<String, GitOpError> {
        let message = message.trim();
        if message.is_empty() {
            return Err(GitOpError::Refused("message de commit vide".to_string()));
        }
        // Ne jamais contourner les hooks avec --no-verify.
        self.run_git(&["add".to_string(), "-A".to_string()])?;
        self.run_git(&[
            "commit".to_string(),
            "-m".to_string(),
            message.to_string(),
        ])?;
        self.head_sha()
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
        validate_branch_name(branch)?;
        let candidate = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        };
        if candidate.symlink_metadata().is_ok() {
            return Err(GitOpError::Refused(format!(
                "chemin de worktree déjà existant : {}",
                candidate.display()
            )));
        }
        let path_str = path.to_str().ok_or_else(|| {
            GitOpError::Refused("chemin de worktree non UTF-8".to_string())
        })?;
        validate_arg_safe("chemin de worktree", path_str)?;
        let mut args = vec![
            "worktree".to_string(),
            "add".to_string(),
            "-b".to_string(),
            branch.to_string(),
            path_str.to_string(),
        ];
        if let Some(base) = base {
            validate_arg_safe("base du worktree", base)?;
            args.push(base.to_string());
        }
        self.run_git(&args).map(|_| ())
    }

    /// Supprime un worktree (`git worktree remove <path>`, sans `--force` :
    /// git refuse seul un worktree sale → `Command`).
    pub fn remove_worktree(&self, path: &Path) -> Result<(), GitOpError> {
        let path_str = path.to_str().ok_or_else(|| {
            GitOpError::Refused("chemin de worktree non UTF-8".to_string())
        })?;
        validate_arg_safe("chemin de worktree", path_str)?;
        let args = vec![
            "worktree".to_string(),
            "remove".to_string(),
            path_str.to_string(),
        ];
        self.run_git(&args).map(|_| ())
    }

    /// `git diff --stat <from>..<to>`, sortie texte bornée.
    pub fn diff_stat(&self, from: &str, to: &str) -> Result<String, GitOpError> {
        validate_arg_safe("référence de départ", from)?;
        validate_arg_safe("référence d'arrivée", to)?;
        let args = vec![
            "diff".to_string(),
            "--stat".to_string(),
            format!("{from}..{to}"),
        ];
        let out = self.run_git(&args)?;
        Ok(out.stdout)
    }
}

/// Lit un flux en ne conservant que `cap + 1` octets (sentinelle de troncature).
fn read_bounded<R: Read>(mut reader: R, cap: usize) -> Vec<u8> {
    let limit = cap.saturating_add(1);
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let keep = limit.saturating_sub(buf.len()).min(n);
                if keep > 0 {
                    buf.extend_from_slice(&chunk[..keep]);
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    buf
}

/// Tronque au plafond et marque la sortie si elle a été coupée.
fn finalize_stream(bytes: Vec<u8>, cap: usize, truncated: &mut bool) -> String {
    if bytes.len() > cap {
        let mut cut = bytes;
        cut.truncate(cap);
        *truncated = true;
        let mut text = String::from_utf8_lossy(&cut).into_owned();
        text.push_str(TRUNCATION_MARKER);
        text
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    }
}