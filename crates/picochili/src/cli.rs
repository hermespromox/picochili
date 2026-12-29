//! CLI definitions, dispatch, exit codes and machine-readable errors.

use crate::config::{Config, ConfigError};
use crate::exit::ExitCode;
use crate::paths::RuntimePaths;
use crate::redact::Redactor;
use clap::{Parser, Subcommand};
use serde_json::json;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Parser, Debug)]
#[command(name = "picochili", version, about = "Low-memory single-user agent")]
pub struct Cli {
    /// Emit machine-readable JSON errors on stderr.
    #[arg(long, global = true, alias = "machine-readable")]
    pub json_errors: bool,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Check toolchain, configuration and platform prerequisites.
    Doctor {
        #[arg(long)]
        config: Option<PathBuf>,
        /// Emit the report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Interactive setup wizard: writes a validated config and secret files.
    Setup {
        /// Config output path (defaults to the resolved config path).
        #[arg(long)]
        output: Option<PathBuf>,
        /// Accept defaults and PICOCHILI_* environment variables.
        #[arg(long)]
        non_interactive: bool,
        /// Overwrite an existing output config.
        #[arg(long)]
        force: bool,
    },
    /// One-shot text request.
    Run {
        #[arg(long)]
        prompt: String,
        /// Persist this turn under an existing or new session id.
        #[arg(long)]
        session: Option<String>,
        /// Auto-approve write_file/patch_file and terminal tool calls (one-shot CLI).
        #[arg(long)]
        approve_writes: bool,
        /// Attach an image (PNG/JPEG/WebP/GIF, <=5 MiB); repeatable up to 3.
        #[arg(long = "attach", value_name = "PATH")]
        attach: Vec<PathBuf>,
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Interactive terminal UI.
    Tui {
        #[arg(long)]
        config: Option<PathBuf>,
        /// Resume an existing session id.
        #[arg(long)]
        session: Option<String>,
    },
    /// OAuth device-code login/status/logout.
    Auth {
        #[arg(long, global = true)]
        config: Option<PathBuf>,
        #[command(subcommand)]
        command: AuthCommand,
    },
    /// Run the daemon until ctrl-c or SIGTERM.
    Daemon {
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Machine-readable local status.
    Status {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Session operations.
    Sessions {
        #[arg(long, global = true)]
        config: Option<PathBuf>,
        #[command(subcommand)]
        command: SessionsCommand,
    },
    /// Import an upstream Hermes home (dry-run by default).
    ImportHermes {
        #[arg(long = "from")]
        from: PathBuf,
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        rollback: bool,
    },
    /// Import an exported OpenClaw/Claw-style data directory (dry-run by default).
    ImportOpenclaw {
        #[arg(long = "from")]
        from: PathBuf,
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        rollback: bool,
        /// Replace an existing unapplied rollback manifest and start a new import.
        #[arg(long)]
        force: bool,
    },
    /// Copy legacy PicoHermes config and data into PicoChili locations.
    Migrate {
        /// Print the migration plan without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Explicit legacy directory to migrate from.
        #[arg(long = "from")]
        from: Option<PathBuf>,
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Skill pending-diff operations.
    Skills {
        #[arg(long, global = true)]
        config: Option<PathBuf>,
        #[command(subcommand)]
        command: SkillsCommand,
    },
    /// Typed tool registry diagnostics.
    Tools {
        #[arg(long, global = true)]
        config: Option<PathBuf>,
        #[command(subcommand)]
        command: ToolsCommand,
    },
    /// Revision-checked memory operations.
    Memory {
        #[arg(long, global = true)]
        config: Option<PathBuf>,
        #[command(subcommand)]
        command: MemoryCommand,
    },
    /// Voice transcription and speech synthesis.
    Voice {
        #[arg(long, global = true)]
        config: Option<PathBuf>,
        #[command(subcommand)]
        command: VoiceCommand,
    },
    /// Task store operations.
    Tasks {
        #[arg(long, global = true)]
        config: Option<PathBuf>,
        #[command(subcommand)]
        command: TasksCommand,
    },
    /// Named, versioned agent profile operations.
    Profiles {
        #[arg(long, global = true)]
        config: Option<PathBuf>,
        #[command(subcommand)]
        command: ProfilesCommand,
    },
    /// User-managed schedule operations (`/cron`).
    Cron {
        #[arg(long, global = true)]
        config: Option<PathBuf>,
        #[command(subcommand)]
        command: CronCommand,
    },
    /// Lightweight workflow DAG operations (`/tasks` board).
    Workflow {
        #[arg(long, global = true)]
        config: Option<PathBuf>,
        #[command(subcommand)]
        command: WorkflowCommand,
    },
    /// AIDV: inspecter les missions (`aidv list|show|tickets|verify|report`)
    /// ou converser (`aidv chat <texte>`).
    Aidv {
        /// Root directory of the mission store (default: `<data_dir>/aidv`).
        #[arg(long, global = true)]
        store: Option<PathBuf>,
        #[command(subcommand)]
        command: AidvCommand,
    },
    /// Safe opt-in upgrade check/apply/rollback (never automatic).
    Update {
        /// Check published checksum against the installed binary (no writes).
        #[arg(long)]
        check: bool,
        /// Download, verify and atomically replace the running binary.
        #[arg(long)]
        apply: bool,
        /// Restore the preserved previous binary.
        #[arg(long)]
        rollback: bool,
        /// Release tag to check/apply (default: latest).
        #[arg(long)]
        version: Option<String>,
        /// Release base URL override (must be HTTPS; defaults to GitHub Releases).
        #[arg(long)]
        base_url: Option<String>,
    },
    /// Read-only host monitoring probe (optional host API extension).
    Probe {
        #[arg(long)]
        host: String,
        #[arg(long)]
        once: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        config: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum TasksCommand {
    List,
    Show {
        id: String,
    },
    Add {
        title: String,
    },
    Resume {
        id: String,
    },
    /// Execute a real agent turn for the task in session `task-<id>`.
    Run {
        id: String,
        /// Allow re-running tasks already marked Done or Failed.
        #[arg(long)]
        force: bool,
    },
    Abandon {
        id: String,
    },
    /// Resolve an uncertain side effect recorded before a crash.
    Reconcile {
        id: String,
        /// Reject the side effect instead of accepting it as done.
        #[arg(long)]
        deny: bool,
        #[arg(long)]
        note: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum CronCommand {
    List,
    Show {
        id: String,
    },
    Add {
        /// Optional positional prompt (alternative to --prompt).
        prompt: Option<String>,
        #[arg(long = "prompt")]
        prompt_flag: Option<String>,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        every: Option<u64>,
        #[arg(long)]
        daily: Option<String>,
        #[arg(long)]
        cron: Option<String>,
        #[arg(long)]
        tz: Option<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long = "skill")]
        skills: Vec<String>,
        #[arg(long)]
        notify_chat_id: Option<i64>,
        #[arg(long)]
        budget_tokens: Option<u64>,
        #[arg(long)]
        missed: Option<String>,
        #[arg(long)]
        external: bool,
        #[arg(long)]
        confirm: bool,
        #[arg(long)]
        disabled: bool,
    },
    Update {
        id: String,
        #[arg(long)]
        prompt: Option<String>,
        #[arg(long)]
        every: Option<u64>,
        #[arg(long)]
        daily: Option<String>,
        #[arg(long)]
        cron: Option<String>,
        #[arg(long)]
        tz: Option<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long = "skill")]
        skills: Vec<String>,
        #[arg(long)]
        notify_chat_id: Option<i64>,
        #[arg(long)]
        budget_tokens: Option<u64>,
        #[arg(long)]
        missed: Option<String>,
        #[arg(long)]
        external: bool,
        #[arg(long)]
        no_external: bool,
        #[arg(long)]
        confirm: bool,
        #[arg(long)]
        enable: bool,
        #[arg(long)]
        disabled: bool,
    },
    Pause {
        id: String,
    },
    Resume {
        id: String,
    },
    Run {
        id: String,
    },
    Confirm {
        id: String,
    },
    Remove {
        id: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum WorkflowCommand {
    /// List workflows (paged).
    List {
        #[arg(long, default_value_t = 0)]
        page: usize,
    },
    Show {
        id: String,
    },
    /// Add a workflow from a bounded JSON definition file.
    Add {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        title: Option<String>,
    },
    /// Execute eligible workflow steps.
    Run {
        id: String,
    },
    /// Recover interrupted nodes and resume eligible steps.
    Resume {
        id: String,
    },
    Block {
        id: String,
        node: String,
        #[arg(long)]
        reason: Option<String>,
    },
    Unblock {
        id: String,
        node: String,
    },
    Approve {
        id: String,
        node: String,
    },
    Deny {
        id: String,
        node: String,
    },
    Remove {
        id: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum AidvCommand {
    /// List missions present in the journal.
    List,
    /// Show a mission's state, phase, contract revision and counts.
    Show {
        /// Mission identifier.
        mission_id: String,
    },
    /// Show a mission's tickets: state, dependencies, criteria, attempt.
    Tickets {
        /// Mission identifier.
        mission_id: String,
    },
    /// Replay evidence for a candidate SHA and print the decision (read-only).
    ///
    /// Exit code 0 when the decision is `Verified`, non-zero (3) otherwise.
    Verify {
        /// Mission identifier.
        mission_id: String,
        /// Candidate commit SHA to verify.
        sha: String,
    },
    /// Print the deterministic text report of a mission (read-only).
    Report {
        /// Mission identifier.
        mission_id: String,
        /// Optional candidate commit SHA to evaluate in the report.
        #[arg(long)]
        sha: Option<String>,
    },
    /// Conversation AIDV naturelle : un tour (message texte libre) qui fait
    /// avancer la mission courante — poser/répondre aux questions, confirmer
    /// ou réviser un brouillon, puis lancer l'exécution selon la phase.
    ///
    /// Commande explicite : le mode AIDV de la conversation (Telegram) n'est
    /// pas requis ; la configuration courante est résolue comme pour les
    /// autres commandes (store `<data_dir>/aidv`, dépôt `workspace`).
    Chat {
        /// Message texte libre (les arguments sont joints par une espace).
        #[arg(value_name = "TEXTE", num_args = 1.., required = true)]
        text: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum ProfilesCommand {
    List,
    Show {
        name: String,
    },
    Create {
        name: String,
        #[arg(long)]
        instructions: String,
        #[arg(long)]
        toolset: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        provider: Option<String>,
        #[arg(long = "tool")]
        tools: Vec<String>,
        #[arg(long)]
        memory_namespace: Option<String>,
        #[arg(long)]
        workspace_subdir: Option<String>,
        #[arg(long)]
        max_turns: Option<u32>,
        #[arg(long)]
        max_tool_calls: Option<u32>,
        #[arg(long)]
        max_output_bytes: Option<usize>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        background: bool,
    },
    Update {
        name: String,
        #[arg(long)]
        instructions: Option<String>,
        #[arg(long)]
        toolset: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        provider: Option<String>,
        #[arg(long = "tool")]
        tools: Vec<String>,
        #[arg(long)]
        memory_namespace: Option<String>,
        #[arg(long)]
        workspace_subdir: Option<String>,
        #[arg(long)]
        max_turns: Option<u32>,
        #[arg(long)]
        max_tool_calls: Option<u32>,
        #[arg(long)]
        max_output_bytes: Option<usize>,
        #[arg(long)]
        description: Option<String>,
    },
    Enable {
        name: String,
    },
    Disable {
        name: String,
    },
    Links,
}

#[derive(Subcommand, Debug)]
pub enum AuthCommand {
    /// Sign in with an OAuth device-code or PKCE flow.
    Login {
        provider: String,
        /// Paste the OAuth callback URL/query instead of listening on loopback.
        #[arg(long)]
        manual: bool,
    },
    /// Show whether stored OAuth tokens exist (never prints tokens).
    Status,
    /// Remove a stored OAuth token.
    Logout { provider: String },
}

#[derive(Subcommand, Debug)]
pub enum SessionsCommand {
    List,
    Show { id: String },
}

#[derive(Subcommand, Debug)]
pub enum ToolsCommand {
    /// List all known tools and availability diagnostics.
    List,
    /// Show metadata and policy diagnostics for one tool.
    Show { name: String },
}

#[derive(Subcommand, Debug)]
pub enum SkillsCommand {
    List,
    Show {
        name: String,
    },
    Run {
        name: String,
    },
    Diff {
        id: String,
    },
    Approve {
        id: String,
    },
    Rollback {
        name: String,
    },
    Propose {
        name: String,
        #[arg(long)]
        body: Option<String>,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Search the configured local skill registry index (paginated).
    Search {
        query: String,
        #[arg(long, default_value_t = 0)]
        page: usize,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Inspect a registry manifest (trust, checksum, capabilities, compatibility).
    Inspect {
        name: String,
    },
    /// Install a compatible, checksum-verified skill from the configured mirror.
    Install {
        name: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Update an installed registry skill to a newer manifest version.
    Update {
        name: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove an installed skill (active file and its version history).
    Remove {
        name: String,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum MemoryCommand {
    Show {
        #[arg(long, default_value = "memory")]
        target: String,
    },
    Add {
        text: String,
        #[arg(long, default_value = "memory")]
        target: String,
        /// Explicit confirmation flag; the explicit subcommand is also an
        /// owner confirmation, so this is accepted for scripts.
        #[arg(long)]
        confirm: bool,
        #[arg(long)]
        expected_revision: Option<u64>,
    },
    Replace {
        old: String,
        new: String,
        #[arg(long, default_value = "memory")]
        target: String,
        #[arg(long)]
        confirm: bool,
        #[arg(long)]
        expected_revision: Option<u64>,
    },
    Remove {
        text: String,
        #[arg(long, default_value = "memory")]
        target: String,
        #[arg(long)]
        confirm: bool,
        #[arg(long)]
        expected_revision: Option<u64>,
    },
    /// Correct an existing fact (alias of replace).
    Edit {
        old: String,
        new: String,
        #[arg(long, default_value = "memory")]
        target: String,
        #[arg(long)]
        confirm: bool,
        #[arg(long)]
        expected_revision: Option<u64>,
    },
    /// Remove a fact and tombstone it from search/indexes.
    Forget {
        text: String,
        #[arg(long, default_value = "memory")]
        target: String,
        #[arg(long)]
        confirm: bool,
        #[arg(long)]
        expected_revision: Option<u64>,
    },
    /// List pending memory proposals from the model `memory` tool.
    Pending,
    /// Apply a pending memory proposal by id.
    Confirm { id: String },
    /// Drop a pending memory proposal by id.
    Reject { id: String },
    /// Embed markdown memories and session summaries into the semantic index.
    Index,
    /// Search the semantic memory index.
    Search { query: String },
    /// Local lexical recall across MEMORY.md/USER.md and sessions (no embeddings).
    Recall { query: String },
}

#[derive(Subcommand, Debug)]
pub enum VoiceCommand {
    /// Transcribe an audio file and print the text.
    Transcribe { file: PathBuf },
    /// Synthesize speech from TEXT and write audio bytes to --out.
    Speak {
        text: String,
        #[arg(long)]
        out: PathBuf,
        /// Overwrite an existing output file.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliError {
    pub exit: ExitCode,
    pub kind: &'static str,
    pub message: String,
    /// Optional final text printed to stdout before the diagnostic.
    pub stdout: Option<String>,
}

impl CliError {
    pub fn usage(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            exit: ExitCode::UsageConfig,
            kind,
            message: message.into(),
            stdout: None,
        }
    }

    pub fn new(exit: ExitCode, kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            exit,
            kind,
            message: message.into(),
            stdout: None,
        }
    }

    pub fn with_stdout(mut self, text: impl Into<String>) -> Self {
        let text = text.into();
        if !text.is_empty() {
            self.stdout = Some(text);
        }
        self
    }

    pub fn not_implemented(command: &str) -> Self {
        Self::usage(
            "not_implemented",
            format!("`{command}` is not implemented in this build"),
        )
    }

    pub fn redacted(self, redactor: &Redactor) -> Self {
        Self {
            message: redactor.redact(&self.message),
            stdout: self.stdout.map(|s| redactor.redact(&s)),
            ..self
        }
    }
}

fn config_cli_error(error: ConfigError) -> CliError {
    CliError::usage("config", error.to_string())
}

fn wants_machine_output(cli: &Cli) -> bool {
    cli.json_errors
        || matches!(
            &cli.command,
            Command::Status { json: true, .. } | Command::Doctor { json: true, .. }
        )
}

pub fn format_machine_error(error: &CliError) -> String {
    let value = json!({
        "ok": false,
        "code": error.kind,
        "exit_code": error.exit.as_i32(),
        "reason": error.exit.reason(),
        "message": error.message,
    });
    value.to_string()
}

fn emit_error(error: &CliError, machine: bool) {
    let redactor = Redactor::new();
    let redacted = error.clone().redacted(&redactor);
    if machine {
        eprintln!("{}", format_machine_error(&redacted));
    } else {
        eprintln!("error: {}", redacted.message);
    }
}

fn config_and_paths(config: Option<&Path>) -> Result<(Config, RuntimePaths), CliError> {
    let path = crate::paths::resolve_config_path(config);
    let cfg = Config::load(&path).map_err(config_cli_error)?;
    let paths = RuntimePaths::from_config(&cfg);
    Ok((cfg, paths))
}

fn startup_data_dir(config_path: &Path) -> std::path::PathBuf {
    match Config::load(config_path) {
        Ok(config) => config.data_dir,
        Err(_) => crate::paths::default_data_dir(),
    }
}

/// Run the safe automatic legacy-location check; never fails startup.
fn run_auto_migration(config_path: &Path) {
    let data_dir = startup_data_dir(config_path);
    for line in crate::migrate::auto_startup(config_path, &data_dir) {
        eprintln!("notice: {line}");
    }
}

fn store_cli_error(error: pico_store::StoreError) -> CliError {
    use pico_store::StoreError;
    match error {
        StoreError::InvalidInput(message) => CliError::usage("usage", message),
        StoreError::Locked { path } => CliError::new(
            ExitCode::StorageRecovery,
            "storage",
            format!("store is locked by another writer: {}", path.display()),
        ),
        StoreError::QuotaExceeded { .. }
        | StoreError::StorageFull { .. }
        | StoreError::Cancelled => {
            CliError::new(ExitCode::ResourceLimit, "resource_limit", error.to_string())
        }
        other => CliError::new(ExitCode::StorageRecovery, "storage", other.to_string()),
    }
}

fn semantic_cli_error(message: String) -> CliError {
    if message.starts_with("embedding request failed")
        || message.starts_with("embedding count mismatch")
        || message.starts_with("embedding client")
    {
        CliError::new(ExitCode::Upstream, "semantic", message)
    } else {
        CliError::usage("semantic", message)
    }
}

fn run_error(error: crate::run::RunError) -> CliError {
    let mut cli = CliError::new(error.exit, error.kind, error.message);
    if let Some(stdout) = error.final_text {
        cli = cli.with_stdout(stdout);
    }
    cli
}

fn cron_cli_error(error: crate::cron_cli::CronError) -> CliError {
    match error {
        crate::cron_cli::CronError::Invalid(message) => CliError::usage("usage", message),
        crate::cron_cli::CronError::Store(message) => {
            CliError::new(ExitCode::StorageRecovery, "storage", message)
        }
        crate::cron_cli::CronError::Turn(error) => run_error(error),
    }
}

fn workflow_cli_error(error: crate::workflow_cli::WorkflowError) -> CliError {
    match error {
        crate::workflow_cli::WorkflowError::Store(error) => store_cli_error(error),
        crate::workflow_cli::WorkflowError::Invalid(message) => CliError::usage("usage", message),
        crate::workflow_cli::WorkflowError::Turn(error) => run_error(error),
    }
}

fn task_run_cli_error(error: crate::tasks_cli::TaskRunError) -> CliError {
    match error {
        crate::tasks_cli::TaskRunError::Store(error) => store_cli_error(error),
        crate::tasks_cli::TaskRunError::Invalid(message) => CliError::usage("usage", message),
        crate::tasks_cli::TaskRunError::Turn(error) => run_error(error),
    }
}

fn current_thread_runtime() -> Result<tokio::runtime::Runtime, CliError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| CliError::new(ExitCode::StorageRecovery, "runtime", e.to_string()))
}

/// Execute one parsed CLI invocation, returning stdout lines or a typed error.
pub fn dispatch(cli: &Cli) -> Result<Vec<String>, CliError> {
    match &cli.command {
        Command::Doctor { config, json } => {
            let resolved = crate::paths::resolve_config_path(config.as_deref());
            run_auto_migration(&resolved);
            doctor(config.as_deref(), *json, cli.json_errors)
        }
        Command::Setup {
            output,
            non_interactive,
            force,
        } => crate::setup::run(output.clone(), *non_interactive, *force)
            .map_err(|message| CliError::usage("setup", message)),
        Command::Run {
            prompt,
            session,
            approve_writes,
            attach,
            config,
        } => {
            if prompt.len() > pico_agent::context::MAX_USER_INPUT_BYTES {
                return Err(CliError::new(
                    ExitCode::ResourceLimit,
                    "resource_limit",
                    format!(
                        "prompt is {} bytes, exceeds user input limit of {} bytes",
                        prompt.len(),
                        pico_agent::context::MAX_USER_INPUT_BYTES
                    ),
                ));
            }
            let resolved = crate::paths::resolve_config_path(config.as_deref());
            run_auto_migration(&resolved);
            let (cfg, paths) = config_and_paths(config.as_deref())?;
            let attachments =
                crate::attachments_cli::load_attachments(&paths.attachments_dir, attach)
                    .map_err(|message| CliError::usage("attachment", message))?;
            let user_content = crate::attachments_cli::build_user_content(prompt, &attachments);
            let runtime = current_thread_runtime()?;
            let gate = if *approve_writes {
                crate::approvals::WriteGate::AutoApprove
            } else {
                crate::approvals::WriteGate::Denied
            };
            let mcp = crate::mcp::McpRuntime::connect(&cfg);
            if let Some(mcp) = &mcp {
                for error in mcp.errors() {
                    eprintln!("notice: {error}");
                }
            }
            let extras = crate::run::TurnExtras {
                attachments: user_content,
                mcp,
                preconnected_mcp: true,
                channel: "cli".to_string(),
                refresh: None,
                agent_runs: Some(std::sync::Arc::new(
                    crate::agent_runs::AgentRunManager::open(&cfg, &paths)
                        .map_err(|message| CliError::usage("agents", message))?,
                )),
                step_hooks: None,
                steering: None,
                extra_system: None,
            };
            let result = runtime.block_on(crate::run::execute_turn_streaming(
                &cfg,
                &paths,
                session.as_deref(),
                prompt,
                None,
                gate,
                extras,
                &mut |_| {},
            ));
            match result {
                Ok(report) => {
                    for notice in &report.notices {
                        eprintln!("notice: {notice}");
                    }
                    Ok(vec![report.final_text])
                }
                Err(error) => {
                    for notice in &error.notices {
                        eprintln!("notice: {notice}");
                    }
                    Err(run_error(error))
                }
            }
        }
        Command::Tui { config, session } => {
            #[cfg(feature = "tui")]
            {
                let (cfg, paths) = config_and_paths(config.as_deref())?;
                crate::tui_cmd::run(cfg, paths, session.clone())
                    .map(|()| Vec::new())
                    .map_err(|message| CliError::new(ExitCode::Upstream, "tui", message))
            }
            #[cfg(not(feature = "tui"))]
            {
                let _ = (config, session);
                Err(CliError::usage(
                    "profile",
                    "`picochili tui` is not compiled in this minimal build; rebuild with --features standard (default) or workstation",
                ))
            }
        }
        Command::Auth { config, command } => {
            let cfg = match config.as_deref() {
                Some(path) => Config::load(path).map_err(config_cli_error)?,
                None => {
                    let path = crate::paths::resolve_config_path(None);
                    if path.exists() {
                        Config::load(&path).map_err(config_cli_error)?
                    } else {
                        crate::auth::default_config()
                            .map_err(|message| CliError::usage("config", message))?
                    }
                }
            };
            let result = match command {
                AuthCommand::Login { provider, manual } => {
                    if provider.trim().eq_ignore_ascii_case("openai-codex") {
                        crate::auth::login_codex(&cfg, *manual)
                    } else {
                        if *manual {
                            return Err(CliError::usage(
                                "auth",
                                "`--manual` is only supported for `auth login openai-codex`",
                            ));
                        }
                        crate::auth::login(&cfg, provider)
                    }
                }
                AuthCommand::Status => crate::auth::status(&cfg),
                AuthCommand::Logout { provider } => crate::auth::logout(&cfg, provider),
            };
            result.map_err(|message| CliError::new(ExitCode::UsageConfig, "auth", message))
        }
        Command::Daemon { config } => {
            let path = crate::paths::resolve_config_path(config.as_deref());
            run_auto_migration(&path);
            let cfg = Config::load(&path).map_err(config_cli_error)?;
            let lines = crate::daemon::run(cfg, &path)
                .map_err(|error| CliError::new(error.exit, error.kind, error.message))?;
            if crate::update::restart_requested() {
                return crate::update::exec_self().map_err(|message| {
                    CliError::new(ExitCode::StorageRecovery, "update", message)
                });
            }
            Ok(lines)
        }
        Command::Status { config, json } => crate::status::status_lines(config.as_deref(), *json)
            .map_err(|error| match error {
                crate::status::StatusError::Config(error) => config_cli_error(error),
                crate::status::StatusError::Storage(message) => {
                    CliError::new(ExitCode::StorageRecovery, "storage", message)
                }
            }),
        Command::Sessions { config, command } => {
            let (cfg, paths) = config_and_paths(config.as_deref())?;
            match command {
                SessionsCommand::List => {
                    crate::sessions::list_sessions(&cfg, &paths).map_err(store_cli_error)
                }
                SessionsCommand::Show { id } => {
                    crate::paths::validate_session_id(id)
                        .map_err(|(exit, kind, message)| CliError::new(exit, kind, message))?;
                    crate::sessions::show_session(&cfg, &paths, id).map_err(store_cli_error)
                }
            }
        }
        Command::ImportHermes {
            from,
            config,
            dry_run,
            apply,
            rollback,
        } => {
            let modes = usize::from(*dry_run) + usize::from(*apply) + usize::from(*rollback);
            if modes > 1 {
                return Err(CliError::usage(
                    "usage",
                    "`--dry-run`, `--apply` and `--rollback` are mutually exclusive",
                ));
            }
            if from.as_os_str().is_empty() {
                return Err(CliError::usage("usage", "`--from` path must not be empty"));
            }
            let (_cfg, paths) = config_and_paths(config.as_deref())?;
            crate::import_cli::run(&paths, from, *apply, *rollback).map_err(store_cli_error)
        }
        Command::ImportOpenclaw {
            from,
            config,
            dry_run,
            apply,
            rollback,
            force,
        } => {
            let modes = usize::from(*dry_run) + usize::from(*apply) + usize::from(*rollback);
            if modes > 1 {
                return Err(CliError::usage(
                    "usage",
                    "`--dry-run`, `--apply` and `--rollback` are mutually exclusive",
                ));
            }
            if from.as_os_str().is_empty() {
                return Err(CliError::usage("usage", "`--from` path must not be empty"));
            }
            let (cfg, paths) = config_and_paths(config.as_deref())?;
            crate::import_openclaw::run(&cfg, &paths, from, *apply, *rollback, *force)
                .map_err(store_cli_error)
        }
        Command::Migrate {
            dry_run,
            from,
            config,
        } => {
            let config_path = crate::paths::resolve_config_path(config.as_deref());
            let data_dir = if let Some(explicit) = config.as_deref() {
                if explicit.exists() {
                    Config::load(explicit).map_err(config_cli_error)?.data_dir
                } else {
                    crate::paths::default_data_dir()
                }
            } else {
                startup_data_dir(&config_path)
            };
            crate::migrate::migrate(from.as_deref(), &config_path, &data_dir, *dry_run)
                .map_err(store_cli_error)
        }
        Command::Skills { config, command } => {
            let (cfg, paths) = config_and_paths(config.as_deref())?;
            match command {
                SkillsCommand::List => crate::skills_cli::list(&paths).map_err(store_cli_error),
                SkillsCommand::Show { name } => {
                    if name.trim().is_empty() {
                        return Err(CliError::usage("usage", "skill name must not be empty"));
                    }
                    crate::skills_cli::show(&paths, name).map_err(store_cli_error)
                }
                SkillsCommand::Run { name } => {
                    if name.trim().is_empty() {
                        return Err(CliError::usage("usage", "skill name must not be empty"));
                    }
                    crate::skills_cli::run_skill(&paths, name).map_err(store_cli_error)
                }
                SkillsCommand::Diff { id } => {
                    if id.trim().is_empty() {
                        return Err(CliError::usage(
                            "usage",
                            "skill change id must not be empty",
                        ));
                    }
                    crate::skills_cli::diff(&paths, id).map_err(store_cli_error)
                }
                SkillsCommand::Approve { id } => {
                    if id.trim().is_empty() {
                        return Err(CliError::usage(
                            "usage",
                            "skill change id must not be empty",
                        ));
                    }
                    crate::skills_cli::approve(&paths, id).map_err(store_cli_error)
                }
                SkillsCommand::Rollback { name } => {
                    if name.trim().is_empty() {
                        return Err(CliError::usage("usage", "skill name must not be empty"));
                    }
                    crate::skills_cli::rollback(&paths, name).map_err(store_cli_error)
                }
                SkillsCommand::Propose { name, body, file } => {
                    if name.trim().is_empty() {
                        return Err(CliError::usage("usage", "skill name must not be empty"));
                    }
                    crate::skills_cli::propose(&paths, name, body.as_deref(), file.as_deref())
                        .map_err(store_cli_error)
                }
                SkillsCommand::Search { query, page, limit } => {
                    crate::skills_cli::search(&cfg, query, *page, *limit).map_err(store_cli_error)
                }
                SkillsCommand::Inspect { name } => {
                    if name.trim().is_empty() {
                        return Err(CliError::usage("usage", "skill name must not be empty"));
                    }
                    crate::skills_cli::inspect(&cfg, &paths, name).map_err(store_cli_error)
                }
                SkillsCommand::Install { name, dry_run } => {
                    if name.trim().is_empty() {
                        return Err(CliError::usage("usage", "skill name must not be empty"));
                    }
                    crate::skills_cli::install(&cfg, &paths, name, *dry_run)
                        .map_err(store_cli_error)
                }
                SkillsCommand::Update { name, dry_run } => {
                    if name.trim().is_empty() {
                        return Err(CliError::usage("usage", "skill name must not be empty"));
                    }
                    crate::skills_cli::update(&cfg, &paths, name, *dry_run).map_err(store_cli_error)
                }
                SkillsCommand::Remove { name, dry_run } => {
                    if name.trim().is_empty() {
                        return Err(CliError::usage("usage", "skill name must not be empty"));
                    }
                    crate::skills_cli::remove(&paths, name, *dry_run).map_err(store_cli_error)
                }
            }
        }
        Command::Tools { config, command } => {
            let (cfg, paths) = config_and_paths(config.as_deref())?;
            match command {
                ToolsCommand::List => {
                    crate::agent_tools::tool_report_lines(&cfg, &paths, None).map_err(run_error)
                }
                ToolsCommand::Show { name } => {
                    if name.trim().is_empty() {
                        return Err(CliError::usage("usage", "tool name must not be empty"));
                    }
                    crate::agent_tools::tool_report_lines(&cfg, &paths, Some(name))
                        .map_err(run_error)
                }
            }
        }
        Command::Memory { config, command } => {
            let (cfg, paths) = config_and_paths(config.as_deref())?;
            match command {
                MemoryCommand::Index => {
                    let embedder = crate::semantic_cli::build_embedder(&cfg)
                        .map_err(|message| CliError::usage("config", message))?;
                    crate::semantic_cli::index_with_embedder(&cfg, &paths, &embedder)
                        .map_err(semantic_cli_error)
                }
                MemoryCommand::Search { query } => {
                    let embedder = crate::semantic_cli::build_embedder(&cfg)
                        .map_err(|message| CliError::usage("config", message))?;
                    let hits =
                        crate::semantic_cli::search_with_embedder(&cfg, &paths, query, &embedder)
                            .map_err(semantic_cli_error)?;
                    Ok(crate::semantic_cli::format_hits(&hits))
                }
                MemoryCommand::Show { target } => {
                    let target =
                        crate::memory_cli::MemoryTarget::parse(target).map_err(store_cli_error)?;
                    crate::memory_cli::show(&paths, target).map_err(store_cli_error)
                }
                MemoryCommand::Add {
                    text,
                    target,
                    confirm: _,
                    expected_revision,
                } => {
                    let target =
                        crate::memory_cli::MemoryTarget::parse(target).map_err(store_cli_error)?;
                    crate::memory_cli::add(&paths, target, text, *expected_revision)
                        .map_err(store_cli_error)
                }
                MemoryCommand::Replace {
                    old,
                    new,
                    target,
                    confirm: _,
                    expected_revision,
                } => {
                    let target =
                        crate::memory_cli::MemoryTarget::parse(target).map_err(store_cli_error)?;
                    crate::memory_cli::replace(&paths, target, old, new, *expected_revision)
                        .map_err(store_cli_error)
                }
                MemoryCommand::Remove {
                    text,
                    target,
                    confirm: _,
                    expected_revision,
                } => {
                    let target =
                        crate::memory_cli::MemoryTarget::parse(target).map_err(store_cli_error)?;
                    crate::memory_cli::remove(&paths, target, text, *expected_revision)
                        .map_err(store_cli_error)
                }
                MemoryCommand::Edit {
                    old,
                    new,
                    target,
                    confirm: _,
                    expected_revision,
                } => {
                    let target =
                        crate::memory_cli::MemoryTarget::parse(target).map_err(store_cli_error)?;
                    crate::memory_cli::edit(&paths, target, old, new, *expected_revision)
                        .map_err(store_cli_error)
                }
                MemoryCommand::Forget {
                    text,
                    target,
                    confirm: _,
                    expected_revision,
                } => {
                    let target =
                        crate::memory_cli::MemoryTarget::parse(target).map_err(store_cli_error)?;
                    crate::memory_cli::forget(&paths, target, text, *expected_revision)
                        .map_err(store_cli_error)
                }
                MemoryCommand::Recall { query } => {
                    let owner = cfg.telegram.owner_id.to_string();
                    crate::memory_cli::search(&cfg, &paths, &owner, query).map_err(store_cli_error)
                }
                MemoryCommand::Pending => {
                    crate::memory_cli::pending(&paths).map_err(store_cli_error)
                }
                MemoryCommand::Confirm { id } => {
                    if id.trim().is_empty() {
                        return Err(CliError::usage(
                            "usage",
                            "pending memory id must not be empty",
                        ));
                    }
                    crate::memory_cli::confirm(&paths, id).map_err(store_cli_error)
                }
                MemoryCommand::Reject { id } => {
                    if id.trim().is_empty() {
                        return Err(CliError::usage(
                            "usage",
                            "pending memory id must not be empty",
                        ));
                    }
                    crate::memory_cli::reject(&paths, id).map_err(store_cli_error)
                }
            }
        }
        Command::Voice { config, command } => {
            let (cfg, _paths) = config_and_paths(config.as_deref())?;
            match command {
                VoiceCommand::Transcribe { file } => {
                    crate::voice_cli::transcribe(&cfg, file).map(|text| vec![text])
                }
                VoiceCommand::Speak { text, out, force } => {
                    crate::voice_cli::speak(&cfg, text, out, *force)
                }
            }
        }
        Command::Tasks { config, command } => {
            let (cfg, _paths) = config_and_paths(config.as_deref())?;
            let data_dir = cfg.data_dir.as_path();
            match command {
                TasksCommand::List => crate::tasks_cli::list(data_dir).map_err(store_cli_error),
                TasksCommand::Show { id } => {
                    crate::tasks_cli::show(data_dir, id).map_err(store_cli_error)
                }
                TasksCommand::Add { title } => {
                    crate::tasks_cli::add(data_dir, title).map_err(store_cli_error)
                }
                TasksCommand::Resume { id } => {
                    crate::tasks_cli::resume(data_dir, id).map_err(store_cli_error)
                }
                TasksCommand::Run { id, force } => {
                    let (cfg, paths) = config_and_paths(config.as_deref())?;
                    let runtime = current_thread_runtime()?;
                    runtime
                        .block_on(crate::tasks_cli::run_task(&cfg, &paths, id, *force))
                        .map_err(task_run_cli_error)
                }
                TasksCommand::Abandon { id } => {
                    crate::tasks_cli::abandon(data_dir, id).map_err(store_cli_error)
                }
                TasksCommand::Reconcile { id, deny, note } => {
                    crate::tasks_cli::reconcile(data_dir, id, !*deny, note.as_deref())
                        .map_err(store_cli_error)
                }
            }
        }
        Command::Profiles { config, command } => {
            let (cfg, paths) = config_and_paths(config.as_deref())?;
            crate::agent_profiles::run_cli_command(&cfg, &paths, command)
                .map_err(|message| CliError::usage("profiles", message))
        }
        Command::Cron { config, command } => {
            let (cfg, paths) = config_and_paths(config.as_deref())?;
            let missed =
                |value: &Option<String>| -> Result<Option<pico_gateway::MissedPolicy>, CliError> {
                    match value {
                        Some(text) => crate::cron_cli::parse_missed(text)
                            .map(Some)
                            .map_err(|message| CliError::usage("usage", message)),
                        None => Ok(None),
                    }
                };
            let result = match command {
                CronCommand::List => crate::cron_cli::list(&cfg, &paths),
                CronCommand::Show { id } => crate::cron_cli::show(&cfg, &paths, id),
                CronCommand::Add {
                    prompt,
                    prompt_flag,
                    id,
                    every,
                    daily,
                    cron,
                    tz,
                    session,
                    skills,
                    notify_chat_id,
                    budget_tokens,
                    missed: missed_flag,
                    external,
                    confirm,
                    disabled,
                } => {
                    let spec = crate::cron_cli::AddSpec {
                        id: id.clone(),
                        prompt: prompt_flag
                            .clone()
                            .or_else(|| prompt.clone())
                            .unwrap_or_default(),
                        every: *every,
                        daily: daily.clone(),
                        cron: cron.clone(),
                        tz: tz.clone(),
                        session: session.clone(),
                        skills: skills.clone(),
                        notify_chat_id: *notify_chat_id,
                        budget_tokens: *budget_tokens,
                        missed: missed(missed_flag)?,
                        external: *external,
                        confirm: *confirm,
                        disabled: *disabled,
                    };
                    crate::cron_cli::add_from_spec(&cfg, &paths, &spec)
                }
                CronCommand::Update {
                    id,
                    prompt,
                    every,
                    daily,
                    cron,
                    tz,
                    session,
                    skills,
                    notify_chat_id,
                    budget_tokens,
                    missed: missed_flag,
                    external,
                    no_external,
                    confirm,
                    enable,
                    disabled,
                } => {
                    let external = if *external {
                        Some(true)
                    } else if *no_external {
                        Some(false)
                    } else {
                        None
                    };
                    let disabled = if *disabled {
                        Some(true)
                    } else if *enable {
                        Some(false)
                    } else {
                        None
                    };
                    let spec = crate::cron_cli::UpdateSpec {
                        prompt: prompt.clone(),
                        every: *every,
                        daily: daily.clone(),
                        cron: cron.clone(),
                        tz: tz.clone(),
                        session: session.clone(),
                        skills: if skills.is_empty() {
                            None
                        } else {
                            Some(skills.clone())
                        },
                        notify_chat_id: *notify_chat_id,
                        budget_tokens: *budget_tokens,
                        missed: missed(missed_flag)?,
                        external,
                        confirm: *confirm,
                        disabled,
                    };
                    crate::cron_cli::update_from_spec(&cfg, &paths, id, &spec)
                }
                CronCommand::Pause { id } => crate::cron_cli::pause(&cfg, &paths, id),
                CronCommand::Resume { id } => crate::cron_cli::resume(&cfg, &paths, id),
                CronCommand::Confirm { id } => crate::cron_cli::confirm(&cfg, &paths, id),
                CronCommand::Remove { id } => crate::cron_cli::remove(&cfg, &paths, id),
                CronCommand::Run { id } => {
                    let runtime = current_thread_runtime()?;
                    runtime.block_on(crate::cron_cli::run_once(&cfg, &paths, id))
                }
            };
            result.map_err(cron_cli_error)
        }
        Command::Workflow { config, command } => {
            let (cfg, paths) = config_and_paths(config.as_deref())?;
            let result = match command {
                WorkflowCommand::List { page } => crate::workflow_cli::list(&paths, *page),
                WorkflowCommand::Show { id } => crate::workflow_cli::show(&paths, id),
                WorkflowCommand::Add { file, id, title } => crate::workflow_cli::add_from_file(
                    &paths,
                    id.as_deref(),
                    title.as_deref(),
                    file,
                ),
                WorkflowCommand::Run { id } | WorkflowCommand::Resume { id } => {
                    let runtime = current_thread_runtime()?;
                    runtime.block_on(crate::workflow_cli::run(&cfg, &paths, id))
                }
                WorkflowCommand::Block { id, node, reason } => {
                    crate::workflow_cli::block(&paths, id, node, reason.as_deref().unwrap_or(""))
                }
                WorkflowCommand::Unblock { id, node } => {
                    crate::workflow_cli::unblock(&paths, id, node)
                }
                WorkflowCommand::Approve { id, node } => {
                    crate::workflow_cli::approve(&paths, id, node, true)
                }
                WorkflowCommand::Deny { id, node } => {
                    crate::workflow_cli::approve(&paths, id, node, false)
                }
                WorkflowCommand::Remove { id } => crate::workflow_cli::remove(&paths, id),
            };
            result.map_err(workflow_cli_error)
        }
        Command::Aidv { store, command } => {
            let outcome = crate::aidv_cli::execute_aidv(command, store.as_deref());
            if outcome.exit_code == ExitCode::Ok.as_i32() {
                Ok(outcome.stdout.lines().map(str::to_string).collect())
            } else {
                let (exit, kind, message) = match outcome.exit_code {
                    code if code == ExitCode::UsageConfig.as_i32() => {
                        (ExitCode::UsageConfig, "usage", outcome.stderr)
                    }
                    code if code == ExitCode::Policy.as_i32() => {
                        let message = if outcome.stderr.is_empty() {
                            "vérification non concluante; aucun état modifié".to_string()
                        } else {
                            outcome.stderr
                        };
                        (ExitCode::Policy, "aidv", message)
                    }
                    _ => (ExitCode::StorageRecovery, "storage", outcome.stderr),
                };
                Err(CliError::new(exit, kind, message).with_stdout(outcome.stdout))
            }
        }
        Command::Update {
            check,
            apply,
            rollback,
            version,
            base_url,
        } => {
            let modes = usize::from(*check) + usize::from(*apply) + usize::from(*rollback);
            if modes > 1 {
                return Err(CliError::usage(
                    "usage",
                    "`--check`, `--apply` and `--rollback` are mutually exclusive",
                ));
            }
            let mode = if *apply {
                crate::update::UpdateMode::Apply
            } else if *rollback {
                crate::update::UpdateMode::Rollback
            } else {
                crate::update::UpdateMode::Check
            };
            crate::update::run(mode, version.as_deref(), base_url.as_deref())
                .map_err(|message| CliError::new(ExitCode::Upstream, "update", message))
        }
        Command::Probe {
            host,
            once: _,
            json,
            config,
        } => {
            if host.trim().is_empty() {
                return Err(CliError::usage("usage", "`--host` alias must not be empty"));
            }
            let (cfg, _paths) = config_and_paths(config.as_deref())?;
            let runtime = current_thread_runtime()?;
            runtime
                .block_on(crate::probe_cli::run_probe_command(&cfg, host, *json))
                .map_err(|message| {
                    let exit = if message.contains("not found") {
                        ExitCode::UsageConfig
                    } else {
                        ExitCode::Upstream
                    };
                    CliError::new(exit, "probe", message)
                })
        }
    }
}

fn crate_markers() -> [&'static str; 6] {
    [
        pico_core::CRATE,
        pico_store::CRATE,
        pico_wire::CRATE,
        pico_agent::CRATE,
        pico_tools::CRATE,
        pico_gateway::CRATE,
    ]
}

fn enabled_channel_names(config: &Config) -> Vec<String> {
    let mut names = vec!["telegram".to_string()];
    for name in config.channels.enabled_names() {
        names.push(name.to_string());
    }
    names
}

fn doctor_report(config: &Config, path: &Path, json_output: bool) -> Vec<String> {
    let status = config.model_turns_status();
    let host_aliases: Vec<&str> = config.hosts.iter().map(|h| h.alias.as_str()).collect();
    let effective_base_url = config
        .provider
        .effective_base_url()
        .unwrap_or_else(|_| config.provider.base_url.clone());
    let preset = config.provider.preset.as_deref().unwrap_or("none");
    let channels = enabled_channel_names(config);
    let web_tools_line = if config.tools.web.enabled {
        format!(
            "tools.web: enabled search={}",
            config.tools.web.search.as_str()
        )
    } else {
        "tools.web: disabled".to_string()
    };
    let terminal_tools_line = if config.tools.terminal.enabled {
        if config.tools.terminal.shell {
            "tools.terminal: enabled shell=true (owner approval required)".to_string()
        } else {
            format!(
                "tools.terminal: enabled commands={}",
                config.tools.terminal.allow_commands.len()
            )
        }
    } else {
        "tools.terminal: disabled".to_string()
    };
    let ssh_tools_line = if config.tools.ssh.enabled {
        let hosts = config
            .tools
            .ssh
            .known_hosts_file
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "none".to_string());
        format!("tools.ssh: enabled hosts={hosts}")
    } else {
        "tools.ssh: disabled".to_string()
    };
    let semantic_line = if config.memory.semantic.enabled {
        format!(
            "memory.semantic: enabled model={} top_k={}",
            config.memory.semantic.model, config.memory.semantic.top_k
        )
    } else {
        "memory.semantic: disabled".to_string()
    };
    let voice_line = if config.voice.configured() {
        "voice: configured".to_string()
    } else {
        "voice: disabled".to_string()
    };
    let a2a_line = if config.a2a.enabled {
        format!(
            "a2a: enabled bind={} path={} run_turn={}",
            config.a2a.bind, config.a2a.path, config.a2a.run_turn
        )
    } else {
        "a2a: disabled".to_string()
    };
    let browser_line = if config.tools.browser.enabled {
        format!(
            "tools.browser: enabled cdp_url={}",
            config.tools.browser.cdp_url
        )
    } else {
        "tools.browser: disabled".to_string()
    };
    let documents_line = if config.tools.documents.enabled {
        "tools.documents: enabled".to_string()
    } else {
        "tools.documents: disabled".to_string()
    };
    let orchestra_line = if config.tools.orchestra.enabled {
        format!(
            "tools.orchestra: enabled agents={} mode={}",
            config.tools.orchestra.max_agents, config.tools.orchestra.mode
        )
    } else {
        "tools.orchestra: disabled".to_string()
    };
    let tasks_line = format!(
        "tasks: dir={} auto_resume={} max_attempts={}",
        crate::tasks_cli::tasks_dir(&config.data_dir).display(),
        if config.tasks.auto_resume {
            "on"
        } else {
            "off"
        },
        config.tasks.max_attempts
    );
    let voice_replies_line = format!(
        "telegram.voice: voice_replies={} voice={}",
        if config.channels.telegram.voice_replies {
            "on"
        } else {
            "off"
        },
        if config.voice.configured() {
            "configured"
        } else {
            "disabled"
        }
    );
    let approvals_line = "approvals: wired (telegram /approve /deny, webui)".to_string();
    let webui_line = if config.webui.enabled {
        format!(
            "webui: enabled bind={} path={}",
            config.webui.bind, config.webui.path
        )
    } else {
        "webui: disabled".to_string()
    };
    let mcp_servers: Vec<serde_json::Value> = config
        .mcp
        .servers
        .iter()
        .map(|server| {
            json!({
                "name": server.name,
                "transport": server.normalized_transport(),
                "enabled": server.enabled,
            })
        })
        .collect();
    let mcp_summary: Vec<String> = config
        .mcp
        .servers
        .iter()
        .filter(|server| server.enabled)
        .map(|server| format!("{}:{}", server.name, server.normalized_transport()))
        .collect();
    let hook_count = config.hooks.hooks.len();
    let oauth_present = crate::auth::token_present(config, "xai-oauth");
    let codex_oauth_present = crate::auth::token_present(config, "openai-codex");
    let failover_chain: Vec<String> = std::iter::once(&config.provider)
        .chain(config.provider.fallbacks.iter())
        .map(|provider| format!("{}:{}", provider.kind, provider.model))
        .collect();
    let attachments_dir = config.data_dir.join("attachments");
    if json_output {
        let value = json!({
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
            "crates": crate_markers(),
            "config_path": path.display().to_string(),
            "data_dir": config.data_dir.display().to_string(),
            "workspace": config.workspace.display().to_string(),
            "provider_kind": config.provider.kind,
            "provider_preset": config.provider.preset,
            "provider_base_url": effective_base_url,
            "provider_model": config.provider.model,
            "model_turns_enabled": status.is_enabled(),
            "model_turns_status": status.as_str(),
            "telegram_configured": true,
            "channels": channels,
            "hosts": host_aliases,
            "tools": {
                "web": {
                    "enabled": config.tools.web.enabled,
                    "search": config.tools.web.search.as_str(),
                },
                "terminal": {
                    "enabled": config.tools.terminal.enabled,
                    "commands": config.tools.terminal.allow_commands.len(),
                    "shell": config.tools.terminal.shell,
                },
                "ssh": {
                    "enabled": config.tools.ssh.enabled,
                    "timeout_secs": config.tools.ssh.timeout_secs,
                    "max_output_bytes": config.tools.ssh.max_output_bytes,
                },
                "subagent_enabled": config.tools.subagent.enabled,
                "browser": {
                    "enabled": config.tools.browser.enabled,
                    "cdp_url": config.tools.browser.cdp_url,
                    "max_text_bytes": config.tools.browser.max_text_bytes,
                },
                "documents": {
                    "enabled": config.tools.documents.enabled,
                    "max_bytes": config.tools.documents.max_bytes,
                },
                "orchestra": {
                    "enabled": config.tools.orchestra.enabled,
                    "max_agents": config.tools.orchestra.max_agents,
                    "mode": config.tools.orchestra.mode,
                    "failure_policy": config.tools.orchestra.failure_policy,
                },
            },
            "memory": {
                "semantic": {
                    "enabled": config.memory.semantic.enabled,
                    "model": config.memory.semantic.model,
                    "top_k": config.memory.semantic.top_k,
                }
            },
            "voice": if config.voice.configured() { "configured" } else { "disabled" },
            "telegram_voice": {
                "voice_replies": config.channels.telegram.voice_replies,
                "voice_configured": config.voice.configured(),
            },
            "approvals": {
                "wired": true,
                "telegram_commands": ["/approve", "/deny"],
            },
            "tasks": {
                "dir": crate::tasks_cli::tasks_dir(&config.data_dir).display().to_string(),
                "auto_resume": config.tasks.auto_resume,
                "max_attempts": config.tasks.max_attempts,
            },
            "a2a": {
                "enabled": config.a2a.enabled,
                "bind": config.a2a.bind,
                "path": config.a2a.path,
                "run_turn": config.a2a.run_turn,
            },
            "webui": {
                "enabled": config.webui.enabled,
                "bind": config.webui.bind,
                "path": config.webui.path,
                "title": config.webui.title,
            },
            "tui_available": true,
            "mcp_servers": mcp_servers,
            "hooks": hook_count,
            "oauth_tokens": {"xai-oauth": oauth_present, "openai-codex": codex_oauth_present},
            "failover_chain": failover_chain,
            "subagent_enabled": config.tools.subagent.enabled,
            "attachments_dir": attachments_dir.display().to_string(),
            "tasks_dir": crate::tasks_cli::tasks_dir(&config.data_dir).display().to_string(),
            "profile": {
                "build": crate::profile::build_profile(),
                "runtime": config.profile.preset.as_str(),
            },
            "target": crate::profile::target_label(),
            "capabilities": crate::profile::runtime_capabilities(config)
                .into_iter()
                .map(|(name, enabled, detail)| json!({
                    "name": name,
                    "enabled": enabled,
                    "detail": detail,
                }))
                .collect::<Vec<_>>(),
            "limitations": "compiled target only; cross-compilation does not prove execution; MCP/extensions/channels/browser/voice/A2A are not splittable yet",
        });
        return vec![value.to_string()];
    }
    let mut lines = vec![
        format!("picochili {}", env!("CARGO_PKG_VERSION")),
        format!("config: ok ({})", path.display()),
        format!("data_dir: {}", config.data_dir.display()),
        format!("workspace: {}", config.workspace.display()),
        format!(
            "provider: kind={} preset={} base_url={} model={} model_turns={}",
            config.provider.kind,
            preset,
            effective_base_url,
            config.provider.model,
            status.as_str()
        ),
        "telegram: configured (owner identity present)".to_string(),
        format!("channels: {}", channels.join(", ")),
        format!(
            "hosts: {} ({})",
            config.hosts.len(),
            host_aliases.join(", ")
        ),
        web_tools_line,
        terminal_tools_line,
        ssh_tools_line,
        semantic_line,
        voice_line,
        voice_replies_line,
        a2a_line,
        browser_line,
        documents_line,
        orchestra_line,
        tasks_line,
        approvals_line,
        webui_line,
        "tui: available".to_string(),
        if mcp_summary.is_empty() {
            "mcp: 0 enabled servers".to_string()
        } else {
            format!(
                "mcp: {} enabled server(s) ({})",
                mcp_summary.len(),
                mcp_summary.join(", ")
            )
        },
        format!("hooks: {hook_count}"),
        format!(
            "oauth: xai-oauth stored={}",
            if oauth_present { "true" } else { "false" }
        ),
        format!(
            "oauth: openai-codex stored={}",
            if codex_oauth_present { "yes" } else { "no" }
        ),
        format!("failover: {}", failover_chain.join(" -> ")),
        format!(
            "subagent: {}",
            if config.tools.subagent.enabled {
                "enabled"
            } else {
                "disabled"
            }
        ),
        format!("attachments_dir: {}", attachments_dir.display()),
    ];
    lines.extend(crate::profile::doctor_lines(config));
    for marker in crate_markers() {
        lines.push(format!("crate: {marker}"));
    }
    lines
}

/// Doctor report for a concrete config path, used by `setup` after writing.
pub fn doctor_lines_for_path(path: &Path) -> Result<Vec<String>, CliError> {
    let config = Config::load(path).map_err(config_cli_error)?;
    config.validate_production().map_err(config_cli_error)?;
    Ok(doctor_report(&config, path, false))
}

fn doctor(
    config_path: Option<&Path>,
    json_output: bool,
    global_json_errors: bool,
) -> Result<Vec<String>, CliError> {
    let mut lines = Vec::new();
    if let Some(path) = config_path {
        let config = Config::load(path).map_err(config_cli_error)?;
        config.validate_production().map_err(config_cli_error)?;
        lines.extend(doctor_report(&config, path, json_output));
    } else if json_output {
        let value = json!({
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
            "crates": crate_markers(),
            "config_path": null,
        });
        lines.push(value.to_string());
    } else {
        lines.push(format!("picochili {}", env!("CARGO_PKG_VERSION")));
        for marker in crate_markers() {
            lines.push(format!("crate: {marker}"));
        }
        if global_json_errors {
            // Machine-readable error flag does not change successful output.
        }
    }
    Ok(lines)
}

/// Run the CLI with an argument vector (including argv[0]), returning the
/// process exit code. Used by `main` and directly testable.
pub fn run_with_args<I, T>(args: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let machine_hint = args
        .iter()
        .any(|arg| arg == "--json-errors" || arg == "--machine-readable");
    let cli = match Cli::try_parse_from(args.clone()) {
        Ok(cli) => cli,
        Err(error) => {
            if error.use_stderr() {
                let message = error.to_string();
                let err = CliError::usage("usage", message);
                emit_error(&err, machine_hint);
                return ExitCode::UsageConfig.as_i32();
            }
            print!("{error}");
            return ExitCode::Ok.as_i32();
        }
    };
    let machine = wants_machine_output(&cli);
    match dispatch(&cli) {
        Ok(lines) => {
            let redactor = Redactor::new();
            for line in lines {
                println!("{}", redactor.redact(&line));
            }
            ExitCode::Ok.as_i32()
        }
        Err(error) => {
            if let Some(stdout) = &error.stdout {
                let redactor = Redactor::new();
                println!("{}", redactor.redact(stdout));
            }
            emit_error(&error, machine);
            error.exit.as_i32()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).unwrap()
    }

    #[test]
    fn doctor_without_config_returns_ok() {
        let cli = parse(&["picochili", "doctor"]);
        let lines = dispatch(&cli).unwrap();
        assert!(lines[0].starts_with("picochili "));
        assert!(lines.iter().any(|l| l == "crate: pico-agent"));
    }

    #[test]
    fn spec_commands_parse_and_report_config_errors_with_exit_2() {
        let cases: &[&[&str]] = &[
            &[
                "picochili",
                "run",
                "--prompt",
                "Summarize the last incident",
            ],
            &[
                "picochili",
                "daemon",
                "--config",
                "/etc/picochili/config.toml",
            ],
            &["picochili", "sessions", "list"],
            &[
                "picochili",
                "import-hermes",
                "--from",
                "/media/hermes-copy",
                "--dry-run",
            ],
            &["picochili", "skills", "diff", "pending-01"],
            &["picochili", "skills", "approve", "pending-01"],
            &["picochili", "probe", "--host", "lab", "--once"],
        ];
        for args in cases {
            let cli = parse(args);
            let err = dispatch(&cli).unwrap_err();
            assert_eq!(err.exit, ExitCode::UsageConfig, "args: {args:?}");
            assert_eq!(err.kind, "config", "args: {args:?}");
        }
        // Status without a config is honest about a missing daemon snapshot.
        let status = parse(&["picochili", "status", "--json"]);
        let lines = dispatch(&status).unwrap();
        let value: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(value["running"], false);
    }

    #[test]
    fn usage_errors_return_code_2() {
        // Missing required prompt is a clap parse error.
        assert!(Cli::try_parse_from(["picochili", "run"]).is_err());
        assert_eq!(run_with_args(["picochili", "run"]), 2);

        let cli = parse(&[
            "picochili",
            "import-hermes",
            "--from",
            "/media/hermes-copy",
            "--dry-run",
            "--apply",
        ]);
        let err = dispatch(&cli).unwrap_err();
        assert_eq!(err.exit, ExitCode::UsageConfig);
        assert_eq!(err.kind, "usage");

        assert_eq!(run_with_args(["picochili", "doctor"]), 0);
    }

    #[test]
    fn run_prompt_limit_uses_resource_limit_exit_code() {
        let huge = "x".repeat(pico_agent::context::MAX_USER_INPUT_BYTES + 1);
        let cli = parse(&["picochili", "run", "--prompt", &huge]);
        let err = dispatch(&cli).unwrap_err();
        assert_eq!(err.exit, ExitCode::ResourceLimit);
        assert_eq!(err.exit.as_u8(), 5);
        assert_eq!(err.kind, "resource_limit");
    }

    #[test]
    fn machine_error_json_is_valid_and_redacted() {
        let err = CliError::usage(
            "config",
            "failed with token=super-secret-value and Bearer abc.def.ghi",
        )
        .redacted(&Redactor::new());
        let text = format_machine_error(&err);
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["code"], "config");
        assert_eq!(value["exit_code"], 2);
        assert!(value["reason"].is_string());
        assert!(!text.contains("super-secret-value"));
        assert!(!text.contains("abc.def.ghi"));
        assert!(text.contains("[REDACTED]"));
    }

    #[test]
    fn doctor_report_with_missing_key_file_is_ok_and_omits_secrets() {
        let example = r#"
schema_version = 1
data_dir = "/var/lib/picochili"
workspace = "/srv/picochili/work"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "qwen3-8b-instruct"
key_file = "/nonexistent/picochili/secrets/model"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "/nonexistent/picochili/secrets/telegram"
owner_id = 42
chat_id = 42
[limits]
active_turns = 1
queue_depth = 16
turn_timeout_secs = 180
max_calls = 16
storage_mib = 64
[[hosts]]
alias = "lab"
url = "https://pve.internalhost.net:8006"
node = "pve"
ca_file = "/etc/picochili/pve-ca.pem"
token_file = "/nonexistent/picochili/secrets/pve"
interval_secs = 30
failures_to_open = 3
successes_to_close = 2
"#;
        let config = Config::parse_str(example).unwrap();
        let lines = doctor_report(&config, Path::new("/tmp/config.toml"), false);
        let joined = lines.join("\n");
        assert!(joined.contains("model_turns=disabled (missing provider key file)"));
        assert!(joined.contains("hosts: 1 (lab)"));
        assert!(!joined.contains("secrets/model"));
        assert!(!joined.contains("secrets/telegram"));

        let json_lines = doctor_report(&config, Path::new("/tmp/config.toml"), true);
        let value: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(value["model_turns_enabled"], false);
        assert_eq!(value["hosts"][0], "lab");
    }

    #[test]
    fn doctor_lists_provider_preset_and_enabled_channels() {
        let example = r#"
schema_version = 1
data_dir = "/var/lib/picochili"
workspace = "/srv/picochili/work"
[provider]
kind = "openai-compatible"
base_url = ""
preset = "deepseek"
model = "deepseek-chat"
key_file = "/nonexistent/picochili/secrets/model"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "/nonexistent/picochili/secrets/telegram"
owner_id = 42
chat_id = 42
[channels.slack]
token_file = "/nonexistent/picochili/secrets/slack"
owner_id = "U1"
chat_id = "C1"
[channels.discord]
token_file = "/nonexistent/picochili/secrets/discord"
owner_id = "1"
chat_id = "2"
[limits]
active_turns = 1
queue_depth = 16
turn_timeout_secs = 180
max_calls = 16
storage_mib = 64
"#;
        let config = Config::parse_str(example).unwrap();
        let lines = doctor_report(&config, Path::new("/tmp/config.toml"), false);
        let joined = lines.join("\n");
        assert!(joined.contains("kind=openai-compatible"), "{joined}");
        assert!(joined.contains("preset=deepseek"), "{joined}");
        assert!(
            joined.contains("base_url=https://api.deepseek.com/v1"),
            "{joined}"
        );
        assert!(
            joined.contains("channels: telegram, discord, slack"),
            "{joined}"
        );

        let json_lines = doctor_report(&config, Path::new("/tmp/config.toml"), true);
        let value: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
        assert_eq!(value["provider_preset"], "deepseek");
        assert_eq!(value["provider_base_url"], "https://api.deepseek.com/v1");
        assert_eq!(value["channels"][0], "telegram");
        assert!(value["channels"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "slack"));
    }

    #[test]
    fn doctor_reports_tools_status_without_secrets() {
        let example = r#"
schema_version = 1
data_dir = "/var/lib/picochili"
workspace = "/srv/picochili/work"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "qwen3-8b-instruct"
key_file = "/nonexistent/picochili/secrets/model"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "/nonexistent/picochili/secrets/telegram"
owner_id = 42
chat_id = 42
[limits]
active_turns = 1
queue_depth = 16
turn_timeout_secs = 180
max_calls = 16
storage_mib = 64
[tools.web]
enabled = true
search = "brave"
brave_api_key_file = "/nonexistent/picochili/secrets/brave-api-key"
[tools.terminal]
enabled = true
shell = false
allow_commands = ["touch", "printf"]
"#;
        let config = Config::parse_str(example).unwrap();
        let lines = doctor_report(&config, Path::new("/tmp/config.toml"), false);
        let joined = lines.join("\n");
        assert!(
            joined.contains("tools.web: enabled search=brave"),
            "{joined}"
        );
        assert!(
            joined.contains("tools.terminal: enabled commands=2"),
            "{joined}"
        );
        assert!(!joined.contains("brave-api-key"), "{joined}");
        assert!(!joined.contains("secrets/brave"), "{joined}");

        let json_lines = doctor_report(&config, Path::new("/tmp/config.toml"), true);
        let value: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
        assert_eq!(value["tools"]["web"]["enabled"], true);
        assert_eq!(value["tools"]["web"]["search"], "brave");
        assert_eq!(value["tools"]["terminal"]["enabled"], true);
        assert_eq!(value["tools"]["terminal"]["commands"], 2);
        assert!(!json_lines[0].contains("brave-api-key"));

        // Default configuration reports web/terminal enabled (shell mode) and ssh disabled.
        let base = example.split("[tools.web]").next().unwrap();
        let defaults = Config::parse_str(base).unwrap();
        let lines = doctor_report(&defaults, Path::new("/tmp/config.toml"), false);
        let joined = lines.join("\n");
        assert!(joined.contains("tools.web: enabled"), "{joined}");
        assert!(
            joined.contains("tools.terminal: enabled shell=true"),
            "{joined}"
        );
        assert!(joined.contains("tools.ssh: disabled"), "{joined}");
    }

    #[test]
    fn doctor_reports_ssh_enabled_without_secrets() {
        let example = r#"
schema_version = 1
data_dir = "/var/lib/picochili"
workspace = "/srv/picochili/work"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "qwen3-8b-instruct"
key_file = "/nonexistent/picochili/secrets/model"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "/nonexistent/picochili/secrets/telegram"
owner_id = 42
chat_id = 42
[limits]
active_turns = 1
queue_depth = 16
turn_timeout_secs = 180
max_calls = 16
storage_mib = 64
[tools.ssh]
enabled = true
known_hosts_file = "/etc/picochili/known_hosts"
key_file = "/nonexistent/picochili/secrets/id_ed25519"
"#;
        let config = Config::parse_str(example).unwrap();
        let lines = doctor_report(&config, Path::new("/tmp/config.toml"), false);
        let joined = lines.join("\n");
        assert!(
            joined.contains("tools.ssh: enabled hosts=/etc/picochili/known_hosts"),
            "{joined}"
        );
        assert!(!joined.contains("id_ed25519"), "{joined}");
        assert!(!joined.contains("secrets/"), "{joined}");

        let json_lines = doctor_report(&config, Path::new("/tmp/config.toml"), true);
        let value: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
        assert_eq!(value["tools"]["ssh"]["enabled"], true);
        assert_eq!(value["tools"]["ssh"]["timeout_secs"], 15);
        assert_eq!(value["tools"]["ssh"]["max_output_bytes"], 16_384);
    }

    #[test]
    fn doctor_lists_v5_channels() {
        let example = r##"
schema_version = 1
data_dir = "/var/lib/picochili"
workspace = "/srv/picochili/work"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "qwen3-8b-instruct"
key_file = "/nonexistent/picochili/secrets/model"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "/nonexistent/picochili/secrets/telegram"
owner_id = 42
chat_id = 42
[channels.whatsapp_cloud]
phone_number_id = "123"
token_file = "/nonexistent/whatsapp-token"
owner_id = "15551230001"
chat_id = "15551230001"
bind = "127.0.0.1:8080"
path = "/webhooks/whatsapp"
secret_file = "/nonexistent/whatsapp-secret"
[channels.ntfy]
topic = "alerts"
[channels.irc]
host = "irc.internalhost.net"
nick = "pico"
channels = ["#pico"]
owner_id = "alice"
[channels.email]
imap_host = "imap.internalhost.net"
smtp_host = "smtp.internalhost.net"
username = "bot@internalhost.net"
password_file = "/nonexistent/email-password"
from_address = "bot@internalhost.net"
owner_id = "owner@internalhost.net"
[limits]
active_turns = 1
queue_depth = 16
turn_timeout_secs = 180
max_calls = 16
storage_mib = 64
"##;
        let config = Config::parse_str(example).unwrap();
        let lines = doctor_report(&config, Path::new("/tmp/config.toml"), false);
        let joined = lines.join("\n");
        assert!(
            joined.contains("channels: telegram, whatsapp_cloud, ntfy, irc, email"),
            "{joined}"
        );

        let json_lines = doctor_report(&config, Path::new("/tmp/config.toml"), true);
        let value: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
        let channels = value["channels"].as_array().unwrap();
        for expected in ["telegram", "whatsapp_cloud", "ntfy", "irc", "email"] {
            assert!(
                channels.iter().any(|c| c == expected),
                "missing {expected}: {channels:?}"
            );
        }
    }

    #[test]
    fn memory_pending_confirm_and_reject_through_cli() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let data = root.join("data");
        let work = root.join("work");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let key = root.join("key");
        let token = root.join("token");
        std::fs::write(&key, "k\n").unwrap();
        std::fs::write(&token, "t\n").unwrap();
        let cfg = root.join("config.toml");
        std::fs::write(
            &cfg,
            format!(
                r#"schema_version = 1
data_dir = "{}"
workspace = "{}"

[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "test-model"
key_file = "{}"
context_tokens = 8192
reserve_output_tokens = 1024

[telegram]
token_file = "{}"
owner_id = 42
chat_id = 77

[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
"#,
                data.display(),
                work.display(),
                key.display(),
                token.display()
            ),
        )
        .unwrap();
        let config = crate::config::Config::load(&cfg).unwrap();
        let paths = RuntimePaths::from_config(&config);
        let pending_dir = paths.data_dir.join("pending");
        std::fs::create_dir_all(&pending_dir).unwrap();
        let record = crate::memory_tool::PendingMemory {
            id: "m-00000000000000aa".to_string(),
            scope: "memory".to_string(),
            action: "add".to_string(),
            text: "cli confirmed fact".to_string(),
            old: None,
            created: 1,
        };
        std::fs::write(
            pending_dir.join(format!("memory-{}.json", record.id)),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        let record2 = crate::memory_tool::PendingMemory {
            id: "m-00000000000000bb".to_string(),
            scope: "user".to_string(),
            action: "add".to_string(),
            text: "rejected fact".to_string(),
            old: None,
            created: 2,
        };
        std::fs::write(
            pending_dir.join(format!("memory-{}.json", record2.id)),
            serde_json::to_vec(&record2).unwrap(),
        )
        .unwrap();
        let cfg_str = cfg.to_string_lossy().to_string();

        let list = dispatch(&parse(&[
            "picochili",
            "memory",
            "pending",
            "--config",
            &cfg_str,
        ]))
        .unwrap();
        assert!(
            list.iter().any(|l| l.contains("m-00000000000000aa")),
            "{list:?}"
        );

        let confirmed = dispatch(&parse(&[
            "picochili",
            "memory",
            "confirm",
            "m-00000000000000aa",
            "--config",
            &cfg_str,
        ]))
        .unwrap();
        assert!(confirmed[0].contains("revision="), "{confirmed:?}");
        let content = std::fs::read_to_string(paths.memory_md).unwrap();
        assert!(content.contains("cli confirmed fact"));

        let rejected = dispatch(&parse(&[
            "picochili",
            "memory",
            "reject",
            "m-00000000000000bb",
            "--config",
            &cfg_str,
        ]))
        .unwrap();
        assert!(rejected[0].contains("rejected"), "{rejected:?}");
        assert!(!pending_dir.join("memory-m-00000000000000bb.json").exists());
        assert!(!paths.user_md.exists());
        assert!(dispatch(&parse(&[
            "picochili",
            "memory",
            "reject",
            "m-00000000000000bb",
            "--config",
            &cfg_str,
        ]))
        .is_err());
    }

    #[test]
    fn config_errors_map_to_exit_2_without_secret_contents() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let missing = dir.join("does-not-exist-config.toml");
        let cli = parse(&["picochili", "doctor", "--config", missing.to_str().unwrap()]);
        let err = dispatch(&cli).unwrap_err();
        assert_eq!(err.exit, ExitCode::UsageConfig);
        assert_eq!(err.kind, "config");
        assert_eq!(err.exit.as_u8(), 2);
    }

    #[test]
    fn doctor_v10_shows_tui_mcp_hooks_oauth_failover_subagent_and_attachments() {
        let example = r#"
schema_version = 1
data_dir = "/var/lib/picochili"
workspace = "/srv/picochili/work"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "primary-model"
key_file = "/nonexistent/picochili/secrets/model"
context_tokens = 8192
reserve_output_tokens = 1024
[[provider.fallback]]
kind = "openai-compatible"
base_url = "https://backup.internalhost.net/v1"
model = "backup-model"
key_file = "/nonexistent/picochili/secrets/backup"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "/nonexistent/picochili/secrets/telegram"
owner_id = 42
chat_id = 42
[limits]
active_turns = 1
queue_depth = 16
turn_timeout_secs = 180
max_calls = 16
storage_mib = 64
[[mcp.server]]
name = "files"
transport = "stdio"
command = "/usr/bin/mcp-files"
[[mcp.server]]
name = "remote"
transport = "http"
url = "https://mcp.internalhost.net/mcp"
enabled = false
[hooks]
hooks = [{ name = "audit", command = ["/bin/echo", '{"action":"allow"}'], events = ["turn_start"] }]
[tools.subagent]
enabled = true
max_turns = 4
"#;
        let config = Config::parse_str(example).unwrap();
        let lines = doctor_report(&config, Path::new("/tmp/config.toml"), false);
        let joined = lines.join("\n");
        assert!(joined.contains("tui: available"), "{joined}");
        assert!(
            joined.contains("mcp: 1 enabled server(s) (files:stdio)"),
            "{joined}"
        );
        assert!(joined.contains("hooks: 1"), "{joined}");
        assert!(joined.contains("oauth: xai-oauth stored=false"), "{joined}");
        assert!(
            joined.contains(
                "failover: openai-compatible:primary-model -> openai-compatible:backup-model"
            ),
            "{joined}"
        );
        assert!(joined.contains("subagent: enabled"), "{joined}");
        assert!(
            joined.contains("attachments_dir: /var/lib/picochili/attachments"),
            "{joined}"
        );
        assert!(!joined.contains("secrets/model"));

        let json_lines = doctor_report(&config, Path::new("/tmp/config.toml"), true);
        let value: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
        assert_eq!(value["tui_available"], true);
        assert_eq!(value["mcp_servers"].as_array().unwrap().len(), 2);
        assert_eq!(value["hooks"], 1);
        assert_eq!(value["oauth_tokens"]["xai-oauth"], false);
        assert_eq!(value["subagent_enabled"], true);
        assert_eq!(value["failover_chain"].as_array().unwrap().len(), 2);
        assert!(value["attachments_dir"]
            .as_str()
            .unwrap()
            .ends_with("attachments"));
    }

    #[test]
    fn status_shows_active_provider_from_config() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cfg = tmp.path().join("config.toml");
        std::fs::write(
            &cfg,
            format!(
                r#"schema_version = 1
data_dir = "{}"
workspace = "{}"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "status-model"
key_file = "/nonexistent/key"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "/nonexistent/token"
owner_id = 1
chat_id = 1
[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
"#,
                tmp.path().join("data").display(),
                tmp.path().join("work").display()
            ),
        )
        .unwrap();
        let lines = crate::status::status_lines(Some(&cfg), false).unwrap();
        let joined = lines.join("\n");
        assert!(
            joined.contains("provider: openai-compatible:status-model"),
            "{joined}"
        );
    }

    #[test]
    fn tui_auth_and_attach_arguments_parse() {
        let tui = parse(&["picochili", "tui", "--session", "s1"]);
        match tui.command {
            Command::Tui { session, .. } => assert_eq!(session.as_deref(), Some("s1")),
            other => panic!("unexpected: {other:?}"),
        }
        let auth = parse(&["picochili", "auth", "login", "xai-oauth"]);
        match auth.command {
            Command::Auth {
                command: AuthCommand::Login { provider, manual },
                ..
            } => {
                assert_eq!(provider, "xai-oauth");
                assert!(!manual);
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert!(matches!(
            parse(&["picochili", "auth", "status"]).command,
            Command::Auth {
                command: AuthCommand::Status,
                ..
            }
        ));
        let run = parse(&[
            "picochili",
            "run",
            "--prompt",
            "look",
            "--attach",
            "a.png",
            "--attach",
            "b.jpg",
        ]);
        match run.command {
            Command::Run { attach, .. } => assert_eq!(attach.len(), 2),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn v12_voice_and_memory_semantic_arguments_parse() {
        let transcribe = parse(&["picochili", "voice", "transcribe", "/tmp/a.wav"]);
        match transcribe.command {
            Command::Voice {
                command: VoiceCommand::Transcribe { file },
                ..
            } => assert_eq!(file, PathBuf::from("/tmp/a.wav")),
            other => panic!("unexpected: {other:?}"),
        }
        let speak = parse(&[
            "picochili",
            "voice",
            "speak",
            "hello world",
            "--out",
            "/tmp/out.mp3",
            "--force",
        ]);
        match speak.command {
            Command::Voice {
                command: VoiceCommand::Speak { text, out, force },
                ..
            } => {
                assert_eq!(text, "hello world");
                assert_eq!(out, PathBuf::from("/tmp/out.mp3"));
                assert!(force);
            }
            other => panic!("unexpected: {other:?}"),
        }
        // --out is required for speak.
        assert!(Cli::try_parse_from(["picochili", "voice", "speak", "hi"]).is_err());
        let index = parse(&["picochili", "memory", "index"]);
        assert!(matches!(
            index.command,
            Command::Memory {
                command: MemoryCommand::Index,
                ..
            }
        ));
        let search = parse(&["picochili", "memory", "search", "rust notes"]);
        match search.command {
            Command::Memory {
                command: MemoryCommand::Search { query },
                ..
            } => assert_eq!(query, "rust notes"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn doctor_v12_reports_new_surfaces_without_secrets() {
        let tmp = tempfile::TempDir::new().unwrap();
        let key = tmp.path().join("voice-key");
        std::fs::write(&key, "secret-token\n").unwrap();
        let example = format!(
            r#"schema_version = 1
data_dir = "/var/lib/picochili"
workspace = "/srv/picochili/work"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "qwen3-8b-instruct"
key_file = "/nonexistent/picochili/secrets/model"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "/nonexistent/picochili/secrets/telegram"
owner_id = 42
chat_id = 42
[limits]
active_turns = 1
queue_depth = 16
turn_timeout_secs = 180
max_calls = 16
storage_mib = 64
[memory.semantic]
enabled = true
key_file = "/nonexistent/embed-key"
model = "embed-model"
[voice]
key_file = "{}"
[a2a]
enabled = true
secret_file = "/nonexistent/a2a-secret"
run_turn = true
[webui]
enabled = true
secret_file = "/nonexistent/webui-secret"
title = "Doctor UI"
[tools.browser]
enabled = true
"#,
            key.display()
        );
        let config = Config::parse_str(&example).unwrap();
        let lines = doctor_report(&config, Path::new("/tmp/config.toml"), false);
        let joined = lines.join("\n");
        assert!(joined.contains("memory.semantic: enabled model=embed-model top_k=5"));
        assert!(joined.contains("voice: configured"));
        assert!(joined.contains("a2a: enabled bind=127.0.0.1:8791 path=/a2a run_turn=true"));
        assert!(joined.contains("tools.browser: enabled cdp_url=http://127.0.0.1:9222"));
        assert!(joined.contains("webui: enabled bind=127.0.0.1:8790 path=/"));
        assert!(!joined.contains("secret-token"));
        assert!(!joined.contains("a2a-secret"));
        assert!(!joined.contains("webui-secret"));
        assert!(!joined.contains("embed-key"));

        let json_lines = doctor_report(&config, Path::new("/tmp/config.toml"), true);
        let value: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
        assert_eq!(value["memory"]["semantic"]["enabled"], true);
        assert_eq!(value["voice"], "configured");
        assert_eq!(value["a2a"]["enabled"], true);
        assert_eq!(value["tools"]["browser"]["enabled"], true);
        assert_eq!(value["webui"]["enabled"], true);
        assert!(!json_lines[0].contains("secret-token"));
    }

    #[test]
    fn tasks_cli_round_trip_on_temp_data_dir() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let data = root.join("data");
        let work = root.join("work");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let key = root.join("key");
        let token = root.join("token");
        std::fs::write(&key, "k\n").unwrap();
        std::fs::write(&token, "t\n").unwrap();
        let cfg = root.join("config.toml");
        std::fs::write(
            &cfg,
            format!(
                r#"schema_version = 1
data_dir = "{}"
workspace = "{}"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "test-model"
key_file = "{}"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "{}"
owner_id = 42
chat_id = 77
[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
"#,
                data.display(),
                work.display(),
                key.display(),
                token.display()
            ),
        )
        .unwrap();
        let cfg_str = cfg.to_string_lossy().to_string();

        let added = dispatch(&parse(&[
            "picochili",
            "tasks",
            "add",
            "Ship v16b",
            "--config",
            &cfg_str,
        ]))
        .unwrap();
        assert!(added[0].starts_with("added task-"), "{added:?}");
        let id = added[0].split_once(' ').unwrap().1.to_string();

        let list = dispatch(&parse(&[
            "picochili",
            "tasks",
            "list",
            "--config",
            &cfg_str,
        ]))
        .unwrap();
        assert_eq!(list.len(), 1);
        assert!(list[0].contains(&id), "{list:?}");
        assert!(list[0].contains("pending"), "{list:?}");
        assert!(list[0].contains("Ship v16b"), "{list:?}");

        let show = dispatch(&parse(&[
            "picochili",
            "tasks",
            "show",
            &id,
            "--config",
            &cfg_str,
        ]))
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&show.join("\n")).unwrap();
        assert_eq!(value["id"], id.as_str());
        assert_eq!(value["status"], "pending");

        let resumed = dispatch(&parse(&[
            "picochili",
            "tasks",
            "resume",
            &id,
            "--config",
            &cfg_str,
        ]))
        .unwrap();
        assert_eq!(resumed, vec![format!("resumed {id}")]);
        // Running tasks cannot resume again.
        let err = dispatch(&parse(&[
            "picochili",
            "tasks",
            "resume",
            &id,
            "--config",
            &cfg_str,
        ]))
        .unwrap_err();
        assert_eq!(err.exit, ExitCode::UsageConfig);

        let abandoned = dispatch(&parse(&[
            "picochili",
            "tasks",
            "abandon",
            &id,
            "--config",
            &cfg_str,
        ]))
        .unwrap();
        assert_eq!(abandoned, vec![format!("abandoned {id}")]);
        let show = dispatch(&parse(&[
            "picochili",
            "tasks",
            "show",
            &id,
            "--config",
            &cfg_str,
        ]))
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&show.join("\n")).unwrap();
        assert_eq!(value["status"], "failed");
        assert!(value["checkpoint"]
            .as_str()
            .unwrap_or("")
            .contains("abandoned"));

        let err = dispatch(&parse(&[
            "picochili",
            "tasks",
            "show",
            "../bad",
            "--config",
            &cfg_str,
        ]))
        .unwrap_err();
        assert_eq!(err.exit, ExitCode::UsageConfig);
    }

    #[test]
    fn doctor_v16b_reports_documents_orchestra_and_tasks() {
        let base = r#"
schema_version = 1
data_dir = "/var/lib/picochili"
workspace = "/srv/picochili/work"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "qwen3-8b-instruct"
key_file = "/nonexistent/picochili/secrets/model"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "/nonexistent/picochili/secrets/telegram"
owner_id = 42
chat_id = 42
[limits]
active_turns = 1
queue_depth = 16
turn_timeout_secs = 180
max_calls = 16
storage_mib = 64
"#;
        let disabled = Config::parse_str(base).unwrap();
        let lines = doctor_report(&disabled, Path::new("/tmp/config.toml"), false);
        let joined = lines.join("\n");
        assert!(joined.contains("tools.documents: disabled"), "{joined}");
        assert!(joined.contains("tools.orchestra: disabled"), "{joined}");
        assert!(
            joined.contains("tasks: dir=/var/lib/picochili/tasks"),
            "{joined}"
        );

        let enabled = Config::parse_str(&format!(
            "{base}\n[tools.documents]\nenabled = true\nmax_bytes = 4096\n\n[tools.orchestra]\nenabled = true\nmax_agents = 3\nmode = \"sequential\"\n"
        ))
        .unwrap();
        let lines = doctor_report(&enabled, Path::new("/tmp/config.toml"), false);
        let joined = lines.join("\n");
        assert!(joined.contains("tools.documents: enabled"), "{joined}");
        assert!(
            joined.contains("tools.orchestra: enabled agents=3 mode=sequential"),
            "{joined}"
        );
        assert!(
            joined.contains("tasks: dir=/var/lib/picochili/tasks"),
            "{joined}"
        );
        assert!(!joined.contains("secrets/model"));
        assert!(!joined.contains("secrets/telegram"));

        let json_lines = doctor_report(&enabled, Path::new("/tmp/config.toml"), true);
        let value: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
        assert_eq!(value["tools"]["documents"]["enabled"], true);
        assert_eq!(value["tools"]["documents"]["max_bytes"], 4096);
        assert_eq!(value["tools"]["orchestra"]["enabled"], true);
        assert_eq!(value["tools"]["orchestra"]["max_agents"], 3);
        assert_eq!(value["tools"]["orchestra"]["mode"], "sequential");
        assert_eq!(value["tasks_dir"], "/var/lib/picochili/tasks");
    }

    #[test]
    fn doctor_v17_reports_tasks_auto_resume_voice_and_approval_wiring_without_secrets() {
        let base = r#"
schema_version = 1
data_dir = "/var/lib/picochili"
workspace = "/srv/picochili/work"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "qwen3-8b-instruct"
key_file = "/nonexistent/picochili/secrets/model"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "/nonexistent/picochili/secrets/telegram"
owner_id = 42
chat_id = 42
[limits]
active_turns = 1
queue_depth = 16
turn_timeout_secs = 180
max_calls = 16
storage_mib = 64
"#;
        let defaults = Config::parse_str(base).unwrap();
        let joined = doctor_report(&defaults, Path::new("/tmp/config.toml"), false).join("\n");
        assert!(
            joined.contains("tasks: dir=/var/lib/picochili/tasks auto_resume=off max_attempts=2"),
            "{joined}"
        );
        assert!(
            joined.contains("telegram.voice: voice_replies=off voice=disabled"),
            "{joined}"
        );
        assert!(
            joined.contains("approvals: wired (telegram /approve /deny"),
            "{joined}"
        );

        let enabled = Config::parse_str(&format!(
            "{base}\n[tasks]\nauto_resume = true\nmax_attempts = 3\n\n[channels.telegram]\nvoice_replies = true\n\n[voice]\nkey_file = \"/nonexistent/picochili/secrets/voice\"\n"
        ))
        .unwrap();
        let lines = doctor_report(&enabled, Path::new("/tmp/config.toml"), false);
        let joined = lines.join("\n");
        assert!(
            joined.contains("tasks: dir=/var/lib/picochili/tasks auto_resume=on max_attempts=3"),
            "{joined}"
        );
        assert!(
            joined.contains("telegram.voice: voice_replies=on voice=disabled"),
            "{joined}"
        );
        assert!(!joined.contains("secrets/voice"), "{joined}");
        assert!(!joined.contains("secrets/model"), "{joined}");
        assert!(!joined.contains("secrets/telegram"), "{joined}");

        let json_lines = doctor_report(&enabled, Path::new("/tmp/config.toml"), true);
        let value: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
        assert_eq!(value["tasks"]["dir"], "/var/lib/picochili/tasks");
        assert_eq!(value["tasks"]["auto_resume"], true);
        assert_eq!(value["tasks"]["max_attempts"], 3);
        assert_eq!(value["telegram_voice"]["voice_replies"], true);
        assert_eq!(value["telegram_voice"]["voice_configured"], false);
        assert_eq!(value["approvals"]["wired"], true);
        assert!(!json_lines[0].contains("secrets/"));
    }

    #[test]
    fn migrate_cli_dry_run_and_apply_with_manifest() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let data = root.join("newdata");
        let config = root.join("config.toml");
        std::fs::write(
            &config,
            format!(
                r#"schema_version = 1
data_dir = "{}"
workspace = "{}"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "test-model"
key_file = "/nonexistent/key"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "/nonexistent/token"
owner_id = 1
chat_id = 1
[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
"#,
                data.display(),
                root.join("work").display()
            ),
        )
        .unwrap();
        let legacy = root.join("legacy");
        std::fs::create_dir_all(legacy.join("memories")).unwrap();
        std::fs::write(legacy.join("memories/MEMORY.md"), "hello\n").unwrap();
        let cfg_str = config.to_string_lossy().to_string();
        let legacy_str = legacy.to_string_lossy().to_string();

        let parsed = parse(&[
            "picochili",
            "migrate",
            "--dry-run",
            "--from",
            &legacy_str,
            "--config",
            &cfg_str,
        ]);
        let lines = dispatch(&parsed).unwrap();
        assert!(lines.join("\n").contains("plan: copy"), "{lines:?}");
        assert!(!data.exists());

        let applied = dispatch(&parse(&[
            "picochili",
            "migrate",
            "--from",
            &legacy_str,
            "--config",
            &cfg_str,
        ]))
        .unwrap();
        assert!(applied.join("\n").contains("manifest:"), "{applied:?}");
        assert_eq!(
            std::fs::read_to_string(data.join("memories/MEMORY.md")).unwrap(),
            "hello\n"
        );
        assert!(data.join("migration/legacy-picohermes.json").is_file());
    }
}
