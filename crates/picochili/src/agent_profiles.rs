//! Named, versioned agent profiles for delegated roles (PC-14).
//!
//! Profiles are small JSON files under `<data_dir>/agent-profiles/` (mode 0600,
//! directory 0700) plus a bounded `links.json` recording task handoffs. No
//! resident agent process or extra runtime is created per profile. Built-in
//! `researcher`, `developer` and `reviewer` profiles are available lazily and
//! can be overridden/disabled by persisting a profile with the same name.
//! Invalid role policies fail closed: unknown toolsets, delegation tools,
//! unauthorized models/providers, unsafe paths, disabled profiles and oversized
//! fields are refused before any child starts.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use pico_agent::subagent::{
    is_delegation_tool_name, validate_relative_subdir, AgentToolset, MAX_SUBAGENT_TURNS,
};
use pico_store::fsutil::{atomic_write, ensure_dir_700};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::paths::{now_unix, RuntimePaths};
use crate::subagent_tool::{
    authorize_model_override, authorize_toolset, validate_memory_namespace, DelegateRequest,
};

/// Maximum profile name bytes; names match `[a-z0-9_-]{1,32}`.
pub const MAX_PROFILE_NAME_BYTES: usize = 32;
/// Maximum profile instruction bytes.
pub const MAX_PROFILE_INSTRUCTIONS_BYTES: usize = 4096;
/// Maximum short description bytes.
pub const MAX_PROFILE_DESCRIPTION_BYTES: usize = 160;
/// Maximum bounded history entries kept per profile.
pub const MAX_PROFILE_HISTORY: usize = 16;
/// Maximum persisted task links.
pub const MAX_PROFILE_LINKS: usize = 256;
/// Maximum per-profile output cap.
pub const MAX_PROFILE_OUTPUT_BYTES: usize = 64 * 1024;

static PROFILE_SEQ: AtomicU64 = AtomicU64::new(0);

fn default_max_turns() -> u32 {
    4
}

fn default_max_tool_calls() -> u32 {
    16
}

fn default_max_output_bytes() -> usize {
    pico_agent::subagent::DEFAULT_SUBAGENT_MAX_OUTPUT_BYTES
}

fn default_true() -> bool {
    true
}

/// One persisted named role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentProfile {
    pub name: String,
    pub version: u64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub instructions: String,
    #[serde(default)]
    pub toolset: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    /// Optional further restriction of the toolset's tool names.
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    #[serde(default)]
    pub memory_namespace: Option<String>,
    #[serde(default)]
    pub workspace_subdir: Option<String>,
    #[serde(default = "default_max_turns")]
    pub max_turns: u32,
    #[serde(default = "default_max_tool_calls")]
    pub max_tool_calls: u32,
    #[serde(default = "default_max_output_bytes")]
    pub max_output_bytes: usize,
    /// Background jobs require explicit opt-in and never start when disabled.
    #[serde(default)]
    pub background: bool,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
}

impl AgentProfile {
    pub fn new(name: impl Into<String>, instructions: impl Into<String>) -> Self {
        let now = now_unix();
        Self {
            name: name.into(),
            version: 1,
            enabled: true,
            description: String::new(),
            instructions: instructions.into(),
            toolset: AgentToolset::ReadOnly.as_str().to_string(),
            model: None,
            provider: None,
            allowed_tools: Vec::new(),
            memory_namespace: None,
            workspace_subdir: None,
            max_turns: default_max_turns(),
            max_tool_calls: default_max_tool_calls(),
            max_output_bytes: default_max_output_bytes(),
            background: false,
            created_at: now,
            updated_at: now,
        }
    }

    pub fn parsed_toolset(&self) -> Result<AgentToolset, String> {
        AgentToolset::parse(&self.toolset).ok_or_else(|| {
            format!(
                "profile `{}` has unknown toolset `{}`",
                self.name, self.toolset
            )
        })
    }

    /// True only when the profile is enabled and explicitly a background role.
    pub fn can_autostart(&self) -> bool {
        self.enabled && self.background
    }
}

/// One versioned snapshot in a profile's bounded history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileVersion {
    pub version: u64,
    pub profile: AgentProfile,
    pub archived_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProfileRecord {
    current: AgentProfile,
    #[serde(default)]
    history: Vec<ProfileVersion>,
}

/// Persisted link connecting a profile to a delegated task result reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileLink {
    pub profile: String,
    pub task_id: String,
    pub session_id: String,
    /// Result reference (for example `agent://<task-id>/<agent>`), never logs.
    pub result_ref: String,
    pub status: String,
    pub updated_at: u64,
}

/// Result of resolving a profile for one run.
#[derive(Debug, Clone)]
pub struct ResolvedProfile {
    pub name: String,
    pub instructions: String,
    pub allowed_tools: Vec<String>,
    pub max_turns: u32,
    pub max_tool_calls: u32,
    pub max_output_bytes: usize,
    pub memory_namespace: Option<String>,
    pub workspace_subdir: Option<String>,
}

/// Validate profile name characters and length.
pub fn validate_profile_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_PROFILE_NAME_BYTES {
        return Err(format!(
            "profile name must be 1..={MAX_PROFILE_NAME_BYTES} characters"
        ));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        return Err("profile name must match [a-z0-9_-]".to_string());
    }
    if matches!(name, "." | "..") {
        return Err("profile name is reserved".to_string());
    }
    Ok(())
}

/// Validate a profile structurally and against the owner configuration. Fails
/// closed on invalid role policy.
pub fn validate_profile(config: &Config, profile: &AgentProfile) -> Result<(), String> {
    validate_profile_name(&profile.name)?;
    if profile.instructions.len() > MAX_PROFILE_INSTRUCTIONS_BYTES {
        return Err(format!(
            "profile `{}` instructions exceed {MAX_PROFILE_INSTRUCTIONS_BYTES} bytes",
            profile.name
        ));
    }
    if profile.instructions.trim().is_empty() {
        return Err(format!(
            "profile `{}` instructions must not be empty",
            profile.name
        ));
    }
    if profile.description.len() > MAX_PROFILE_DESCRIPTION_BYTES {
        return Err(format!(
            "profile `{}` description exceeds {MAX_PROFILE_DESCRIPTION_BYTES} bytes",
            profile.name
        ));
    }
    let toolset = profile.parsed_toolset()?;
    authorize_toolset(config, toolset)?;
    authorize_model_override(
        config,
        profile.provider.as_deref(),
        profile.model.as_deref(),
    )?;
    for (index, tool) in profile.allowed_tools.iter().enumerate() {
        let trimmed = tool.trim();
        if trimmed.is_empty() {
            return Err(format!(
                "profile `{}` allowed_tools[{index}] must not be empty",
                profile.name
            ));
        }
        if is_delegation_tool_name(trimmed) {
            return Err(format!(
                "profile `{}` allowed_tools[{index}] must not name a delegation tool",
                profile.name
            ));
        }
        if !toolset.allows_tool(trimmed) {
            return Err(format!(
                "profile `{}` allowed_tools[{index}] `{trimmed}` exceeds toolset `{}`",
                profile.name,
                toolset.as_str()
            ));
        }
    }
    if let Some(namespace) = &profile.memory_namespace {
        validate_memory_namespace(namespace)
            .map_err(|err| format!("profile `{}` memory_namespace: {err}", profile.name))?;
    }
    if let Some(subdir) = &profile.workspace_subdir {
        validate_relative_subdir(
            &format!("profile `{}` workspace_subdir", profile.name),
            subdir,
        )?;
    }
    if profile.max_turns == 0 || profile.max_turns > MAX_SUBAGENT_TURNS {
        return Err(format!(
            "profile `{}` max_turns must be between 1 and {MAX_SUBAGENT_TURNS}",
            profile.name
        ));
    }
    if profile.max_tool_calls == 0 || profile.max_tool_calls > 1024 {
        return Err(format!(
            "profile `{}` max_tool_calls must be between 1 and 1024",
            profile.name
        ));
    }
    if profile.max_output_bytes == 0 || profile.max_output_bytes > MAX_PROFILE_OUTPUT_BYTES {
        return Err(format!(
            "profile `{}` max_output_bytes must be between 1 and {MAX_PROFILE_OUTPUT_BYTES}",
            profile.name
        ));
    }
    Ok(())
}

/// Built-in defaults, usable without any extra runtime or files.
pub fn builtin_profiles() -> Vec<AgentProfile> {
    let now = 0;
    let mut researcher = AgentProfile::new(
        "researcher",
        "You are a research sub-agent for software development. Gather and cite findings using \
the enabled web and read-only tools, stay within your confined workspace, and return a concise \
summary without attempting to delegate.",
    );
    researcher.description = "Read-only research with enabled web tools".to_string();
    researcher.toolset = AgentToolset::Research.as_str().to_string();
    researcher.memory_namespace = Some("researcher".to_string());
    researcher.max_turns = 4;
    researcher.max_tool_calls = 12;
    researcher.created_at = now;
    researcher.updated_at = now;

    let mut developer = AgentProfile::new(
        "developer",
        "You are an engineering sub-agent. Apply small, scoped edits only inside your confined \
workspace; privileged writes and terminal commands require owner approval. Summarize the change.",
    );
    developer.description = "Owner-approved engineering edits".to_string();
    developer.toolset = AgentToolset::Engineering.as_str().to_string();
    developer.memory_namespace = Some("developer".to_string());
    developer.max_turns = 6;
    developer.max_tool_calls = 24;
    developer.created_at = now;
    developer.updated_at = now;

    let mut reviewer = AgentProfile::new(
        "reviewer",
        "You are a code review sub-agent. Read confined workspace code, identify concrete risks \
with file references, and return a concise review summary. Do not modify files.",
    );
    reviewer.description = "Confined read-only code review".to_string();
    reviewer.toolset = AgentToolset::Reviewer.as_str().to_string();
    reviewer.memory_namespace = Some("reviewer".to_string());
    reviewer.max_turns = 4;
    reviewer.max_tool_calls = 12;
    reviewer.created_at = now;
    reviewer.updated_at = now;

    vec![researcher, developer, reviewer]
}

/// Store for named profiles and bounded task links under `data_dir`.
pub struct ProfileStore {
    root: PathBuf,
}

impl ProfileStore {
    pub fn new(data_dir: &Path) -> Result<Self, String> {
        let root = data_dir.join("agent-profiles");
        ensure_dir_700(&root)
            .map_err(|err| format!("cannot create profile directory {}: {err}", root.display()))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn profile_path(&self, name: &str) -> PathBuf {
        self.root.join(format!("{name}.json"))
    }

    fn links_path(&self) -> PathBuf {
        self.root.join("links.json")
    }

    fn read_record(&self, name: &str) -> Result<Option<ProfileRecord>, String> {
        let path = self.profile_path(name);
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                if text.len() > 256 * 1024 {
                    return Err(format!("profile file {} exceeds 256 KiB", path.display()));
                }
                serde_json::from_str::<ProfileRecord>(&text)
                    .map(Some)
                    .map_err(|err| format!("profile `{name}` is invalid: {err}"))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(format!("cannot read profile `{name}`: {err}")),
        }
    }

    fn write_record(&self, record: &ProfileRecord) -> Result<(), String> {
        let path = self.profile_path(&record.current.name);
        let text =
            serde_json::to_vec(record).map_err(|err| format!("cannot serialize profile: {err}"))?;
        atomic_write(&path, &text)
            .map_err(|err| format!("cannot persist profile {}: {err}", path.display()))
    }

    /// List stored profiles merged with built-in defaults (stored overrides).
    pub fn list(&self) -> Result<Vec<AgentProfile>, String> {
        let mut profiles: std::collections::BTreeMap<String, AgentProfile> = builtin_profiles()
            .into_iter()
            .map(|profile| (profile.name.clone(), profile))
            .collect();
        let entries =
            std::fs::read_dir(&self.root).map_err(|err| format!("cannot list profiles: {err}"))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("cannot list profiles: {err}"))?;
            let path = entry.path();
            let Some(name) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".json"))
            else {
                continue;
            };
            if name == "links" || validate_profile_name(name).is_err() {
                continue;
            }
            let record = self.read_record(name)?;
            if let Some(record) = record {
                profiles.insert(name.to_string(), record.current);
            }
        }
        Ok(profiles.into_values().collect())
    }

    /// Fetch one stored or built-in profile.
    pub fn get(&self, name: &str) -> Result<Option<AgentProfile>, String> {
        validate_profile_name(name)?;
        if let Some(record) = self.read_record(name)? {
            return Ok(Some(record.current));
        }
        Ok(builtin_profiles().into_iter().find(|p| p.name == name))
    }

    /// Versioned history (oldest to newest) for a stored profile.
    pub fn history(&self, name: &str) -> Result<Vec<AgentProfile>, String> {
        validate_profile_name(name)?;
        Ok(self
            .read_record(name)?
            .map(|record| {
                record
                    .history
                    .into_iter()
                    .map(|entry| entry.profile)
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Create a new profile (fails if a stored or built-in name already exists).
    pub fn create(
        &self,
        config: &Config,
        mut profile: AgentProfile,
    ) -> Result<AgentProfile, String> {
        validate_profile_name(&profile.name)?;
        if self.read_record(&profile.name)?.is_some()
            || builtin_profiles()
                .iter()
                .any(|builtin| builtin.name == profile.name)
        {
            return Err(format!("profile `{}` already exists", profile.name));
        }
        validate_profile(config, &profile)?;
        let now = now_unix();
        profile.version = 1;
        profile.created_at = now;
        profile.updated_at = now;
        let record = ProfileRecord {
            current: profile.clone(),
            history: Vec::new(),
        };
        self.write_record(&record)?;
        Ok(profile)
    }

    /// Update a profile, bumping its version and archiving the previous one.
    pub fn update(&self, config: &Config, updated: AgentProfile) -> Result<AgentProfile, String> {
        validate_profile_name(&updated.name)?;
        let existing = self
            .get(&updated.name)?
            .ok_or_else(|| format!("profile `{}` does not exist", updated.name))?;
        let mut current = updated;
        validate_profile(config, &current)?;
        let now = now_unix();
        current.version = existing.version.saturating_add(1);
        current.created_at = existing.created_at;
        current.updated_at = now;
        let mut record = self.read_record(&current.name)?.unwrap_or(ProfileRecord {
            current: existing.clone(),
            history: Vec::new(),
        });
        record.history.push(ProfileVersion {
            version: existing.version,
            profile: existing,
            archived_at: now,
        });
        if record.history.len() > MAX_PROFILE_HISTORY {
            let excess = record.history.len() - MAX_PROFILE_HISTORY;
            record.history.drain(0..excess);
        }
        record.current = current.clone();
        self.write_record(&record)?;
        Ok(current)
    }

    /// Enable or disable a profile (disabled profiles never run/autostart).
    pub fn set_enabled(
        &self,
        config: &Config,
        name: &str,
        enabled: bool,
    ) -> Result<AgentProfile, String> {
        let mut profile = self
            .get(name)?
            .ok_or_else(|| format!("profile `{name}` does not exist"))?;
        profile.enabled = enabled;
        self.update(config, profile)
    }

    /// Resolve a profile for a run: closure checks validity and enabled state,
    /// failing closed before any child starts.
    pub fn resolve_for_run(
        &self,
        config: &Config,
        name: &str,
    ) -> Result<(AgentProfile, String), String> {
        let profile = self
            .get(name)?
            .ok_or_else(|| format!("profile `{name}` does not exist"))?;
        if !profile.enabled {
            return Err(format!("profile `{name}` is disabled"));
        }
        validate_profile(config, &profile)?;
        let toolset = profile.parsed_toolset()?;
        let instructions = profile.instructions.clone();
        Ok((
            profile,
            format!("{instructions}\n[toolset={}]", toolset.as_str()),
        ))
    }

    /// Persisted task links (bounded). Missing file means no links yet.
    pub fn links(&self) -> Result<Vec<ProfileLink>, String> {
        let path = self.links_path();
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                if text.len() > 512 * 1024 {
                    return Err("profile links file exceeds 512 KiB".to_string());
                }
                serde_json::from_str(&text)
                    .map_err(|err| format!("profile links are invalid: {err}"))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(format!("cannot read profile links: {err}")),
        }
    }

    /// Record one bounded task handoff link for a profile.
    pub fn record_link(
        &self,
        profile: &str,
        task_id: &str,
        session_id: &str,
        result_ref: &str,
        status: &str,
    ) -> Result<ProfileLink, String> {
        validate_profile_name(profile)?;
        let mut links = self.links()?;
        let link = ProfileLink {
            profile: profile.to_string(),
            task_id: bound_str(task_id, 64),
            session_id: bound_str(session_id, 128),
            result_ref: bound_str(result_ref, 160),
            status: bound_str(status, 32),
            updated_at: now_unix(),
        };
        links.retain(|existing| {
            !(existing.profile == link.profile && existing.task_id == link.task_id)
        });
        links.push(link.clone());
        if links.len() > MAX_PROFILE_LINKS {
            let excess = links.len() - MAX_PROFILE_LINKS;
            links.drain(0..excess);
        }
        let text = serde_json::to_vec(&links)
            .map_err(|err| format!("cannot serialize profile links: {err}"))?;
        atomic_write(&self.links_path(), &text)
            .map_err(|err| format!("cannot persist profile links: {err}"))?;
        Ok(link)
    }

    /// Resolve an optional profile for a typed delegate request. The profile
    /// supplies instructions/toolset/model/limits; explicit request overrides
    /// that would change or widen the profile are refused.
    pub fn apply_to_request(
        &self,
        config: &Config,
        request: &DelegateRequest,
    ) -> Result<(DelegateRequest, Option<ResolvedProfile>), String> {
        let Some(name) = &request.profile else {
            return Ok((request.clone(), None));
        };
        let (profile, _prompt) = self.resolve_for_run(config, name)?;
        let toolset = profile.parsed_toolset()?;
        if request.explicit_toolset && request.toolset != toolset {
            return Err(format!(
                "request toolset `{}` conflicts with profile `{name}` toolset `{}`",
                request.toolset.as_str(),
                toolset.as_str()
            ));
        }
        if let Some(model) = &request.model {
            if profile.model.as_deref() != Some(model.as_str()) {
                return Err(format!(
                    "request model override conflicts with profile `{name}`"
                ));
            }
        }
        if let Some(provider) = &request.provider {
            if profile.provider.as_deref() != Some(provider.as_str()) {
                return Err(format!(
                    "request provider override conflicts with profile `{name}`"
                ));
            }
        }
        let workspace_subdir = match (&profile.workspace_subdir, &request.workspace_subdir) {
            (Some(profile_dir), Some(request_dir)) if profile_dir != request_dir => {
                return Err(format!(
                    "request workspace_subdir conflicts with profile `{name}`"
                ))
            }
            (Some(profile_dir), _) => Some(profile_dir.clone()),
            (None, request_dir) => request_dir.clone(),
        };
        let resolved = DelegateRequest {
            name: request.name.clone(),
            task: request.task.clone(),
            toolset,
            model: profile.model.clone(),
            provider: profile.provider.clone(),
            workspace_subdir,
            cwd_subdir: request.cwd_subdir.clone(),
            session_id: request.session_id.clone(),
            profile: Some(profile.name.clone()),
            explicit_toolset: true,
        };
        let max_turns = profile
            .max_turns
            .min(config.tools.subagent.max_turns.clamp(1, MAX_SUBAGENT_TURNS));
        let max_tool_calls = profile
            .max_tool_calls
            .min(config.tools.subagent.max_total_tool_calls.max(1));
        let run = ResolvedProfile {
            name: profile.name.clone(),
            instructions: profile.instructions.clone(),
            allowed_tools: profile.allowed_tools.clone(),
            max_turns,
            max_tool_calls,
            max_output_bytes: profile.max_output_bytes,
            memory_namespace: profile.memory_namespace.clone(),
            workspace_subdir: resolved.workspace_subdir.clone(),
        };
        Ok((resolved, Some(run)))
    }
}

fn bound_str(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

/// Generate a compact, bounded task/plan id for result references.
pub fn new_task_ref(prefix: &str) -> String {
    let seq = PROFILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let now = now_unix();
    format!("{prefix}-{now:x}-{seq:x}")
}

/// Build a result reference without copying logs: `agent://<task>/<agent>`.
pub fn result_reference(task_ref: &str, agent: &str) -> String {
    format!(
        "agent://{}/{}",
        bound_str(task_ref, 64),
        bound_str(agent, 32)
    )
}

/// CLI helper: list profiles as stable tab-separated lines.
pub fn list_lines(config: &Config, paths: &RuntimePaths) -> Result<Vec<String>, String> {
    let store = ProfileStore::new(&paths.data_dir)?;
    let profiles = store.list()?;
    Ok(profiles
        .into_iter()
        .map(|profile| {
            let valid = validate_profile(config, &profile).is_ok();
            format!(
                "{}\tv{}\tenabled={}\tbackground={}\ttoolset={}\tvalid={}\t{}",
                profile.name,
                profile.version,
                profile.enabled,
                profile.background,
                profile.toolset,
                valid,
                bound_str(&profile.description, 120)
            )
        })
        .collect())
}

/// CLI helper: show one profile with its bounded history.
pub fn show_lines(
    config: &Config,
    paths: &RuntimePaths,
    name: &str,
) -> Result<Vec<String>, String> {
    let store = ProfileStore::new(&paths.data_dir)?;
    let profile = store
        .get(name)?
        .ok_or_else(|| format!("profile `{name}` does not exist"))?;
    validate_profile(config, &profile)?;
    let mut lines = vec![
        format!("name: {}", profile.name),
        format!("version: {}", profile.version),
        format!("enabled: {}", profile.enabled),
        format!("background: {}", profile.background),
        format!("toolset: {}", profile.toolset),
        format!("model: {}", profile.model.as_deref().unwrap_or("-")),
        format!("provider: {}", profile.provider.as_deref().unwrap_or("-")),
        format!(
            "memory_namespace: {}",
            profile.memory_namespace.as_deref().unwrap_or("-")
        ),
        format!(
            "workspace_subdir: {}",
            profile.workspace_subdir.as_deref().unwrap_or("-")
        ),
        format!(
            "limits: max_turns={} max_tool_calls={} max_output_bytes={}",
            profile.max_turns, profile.max_tool_calls, profile.max_output_bytes
        ),
        format!("description: {}", profile.description),
        format!("instructions: {}", profile.instructions),
    ];
    for version in store.history(name)? {
        lines.push(format!(
            "history: version {} ({})",
            version.version, version.updated_at
        ));
    }
    Ok(lines)
}

/// Dispatch `picochili profiles ...` owner commands. All writes are validated
/// against the active configuration and versioned; disable prevents future
/// runs/autostart.
pub fn run_cli_command(
    config: &Config,
    paths: &RuntimePaths,
    command: &crate::cli::ProfilesCommand,
) -> Result<Vec<String>, String> {
    use crate::cli::ProfilesCommand;
    let store = ProfileStore::new(&paths.data_dir)?;
    match command {
        ProfilesCommand::List => list_lines(config, paths),
        ProfilesCommand::Show { name } => show_lines(config, paths, name),
        ProfilesCommand::Create {
            name,
            instructions,
            toolset,
            model,
            provider,
            tools,
            memory_namespace,
            workspace_subdir,
            max_turns,
            max_tool_calls,
            max_output_bytes,
            description,
            background,
        } => {
            validate_profile_name(name)?;
            let mut profile = AgentProfile::new(name.clone(), instructions.clone());
            if let Some(toolset) = toolset {
                profile.toolset = toolset.clone();
            }
            profile.model = model.clone();
            profile.provider = provider.clone();
            profile.allowed_tools = tools.clone();
            profile.memory_namespace = memory_namespace.clone();
            profile.workspace_subdir = workspace_subdir.clone();
            if let Some(value) = max_turns {
                profile.max_turns = *value;
            }
            if let Some(value) = max_tool_calls {
                profile.max_tool_calls = *value;
            }
            if let Some(value) = max_output_bytes {
                profile.max_output_bytes = *value;
            }
            if let Some(value) = description {
                profile.description = value.clone();
            }
            profile.background = *background;
            let created = store.create(config, profile)?;
            Ok(vec![format!(
                "created profile {} v{}",
                created.name, created.version
            )])
        }
        ProfilesCommand::Update {
            name,
            instructions,
            toolset,
            model,
            provider,
            tools,
            memory_namespace,
            workspace_subdir,
            max_turns,
            max_tool_calls,
            max_output_bytes,
            description,
        } => {
            let mut profile = store
                .get(name)?
                .ok_or_else(|| format!("profile `{name}` does not exist"))?;
            if let Some(value) = instructions {
                profile.instructions = value.clone();
            }
            if let Some(value) = toolset {
                profile.toolset = value.clone();
            }
            if let Some(value) = model {
                profile.model = Some(value.clone());
            }
            if let Some(value) = provider {
                profile.provider = Some(value.clone());
            }
            if !tools.is_empty() {
                profile.allowed_tools = tools.clone();
            }
            if let Some(value) = memory_namespace {
                profile.memory_namespace = Some(value.clone());
            }
            if let Some(value) = workspace_subdir {
                profile.workspace_subdir = Some(value.clone());
            }
            if let Some(value) = max_turns {
                profile.max_turns = *value;
            }
            if let Some(value) = max_tool_calls {
                profile.max_tool_calls = *value;
            }
            if let Some(value) = max_output_bytes {
                profile.max_output_bytes = *value;
            }
            if let Some(value) = description {
                profile.description = value.clone();
            }
            let updated = store.update(config, profile)?;
            Ok(vec![format!(
                "updated profile {} v{}",
                updated.name, updated.version
            )])
        }
        ProfilesCommand::Enable { name } => {
            let updated = store.set_enabled(config, name, true)?;
            Ok(vec![format!(
                "enabled profile {} v{}",
                updated.name, updated.version
            )])
        }
        ProfilesCommand::Disable { name } => {
            let updated = store.set_enabled(config, name, false)?;
            Ok(vec![format!(
                "disabled profile {} v{}",
                updated.name, updated.version
            )])
        }
        ProfilesCommand::Links => {
            let links = store.links()?;
            Ok(links
                .into_iter()
                .map(|link| {
                    format!(
                        "{}\t{}\t{}\t{}\t{}",
                        link.profile, link.task_id, link.session_id, link.status, link.result_ref
                    )
                })
                .collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config(tmp: &Path, extra: &str) -> Config {
        Config::parse_str(&format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"
[provider]
kind = "openai-compatible"
preset = "openrouter"
base_url = "https://llm.internalhost.net/v1"
model = "parent-model"
key_file = "/nonexistent"
context_tokens = 8192
reserve_output_tokens = 1024
[telegram]
token_file = "/nonexistent"
owner_id = 1
chat_id = 1
[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
[tools.subagent]
enabled = true
allowed_toolsets = ["research", "reviewer", "engineering"]
allowed_models = ["child-model"]
{extra}
"#,
            tmp.join("data").display(),
            tmp.join("work").display()
        ))
        .unwrap()
    }

    #[test]
    fn defaults_are_usable_without_files_and_listable() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path(), "");
        let store = ProfileStore::new(&config.data_dir).unwrap();
        let list = store.list().unwrap();
        let names: Vec<&str> = list.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["developer", "researcher", "reviewer"]);
        let reviewer = store.get("reviewer").unwrap().unwrap();
        assert_eq!(reviewer.toolset, "reviewer");
        assert!(validate_profile(&config, &reviewer).is_ok());
        let lines = list_lines(&config, &RuntimePaths::from_config(&config)).unwrap();
        assert_eq!(lines.len(), 3);
        assert!(lines.iter().any(|line| line.starts_with("researcher\tv1")));
    }

    #[test]
    fn create_update_disable_version_and_persist() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path(), "");
        let store = ProfileStore::new(&config.data_dir).unwrap();
        let mut profile = AgentProfile::new("tester", "Run tests and report results.");
        profile.toolset = "reviewer".to_string();
        profile.model = Some("child-model".to_string());
        profile.memory_namespace = Some("tester".to_string());
        let created = store.create(&config, profile).unwrap();
        assert_eq!(created.version, 1);
        assert!(store.create(&config, created.clone()).is_err());

        let mut updated = created.clone();
        updated.instructions = "Run tests, report failures precisely.".to_string();
        updated.max_turns = 3;
        let v2 = store.update(&config, updated).unwrap();
        assert_eq!(v2.version, 2);
        assert_eq!(v2.max_turns, 3);
        assert_eq!(store.history("tester").unwrap().len(), 1);
        assert_eq!(store.history("tester").unwrap()[0].version, 1);

        let disabled = store.set_enabled(&config, "tester", false).unwrap();
        assert!(!disabled.enabled);
        assert_eq!(disabled.version, 3);
        let err = store.resolve_for_run(&config, "tester").unwrap_err();
        assert!(err.contains("disabled"), "{err}");

        // Re-open simulates restart: profiles, versions and links persist.
        let store2 = ProfileStore::new(&config.data_dir).unwrap();
        let reloaded = store2.get("tester").unwrap().unwrap();
        assert_eq!(reloaded.version, 3);
        assert!(!reloaded.enabled);
        assert_eq!(store2.history("tester").unwrap().len(), 2);
    }

    #[test]
    fn invalid_role_policies_fail_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path(), "");
        let store = ProfileStore::new(&config.data_dir).unwrap();

        let mut bad = AgentProfile::new("bad", "x");
        bad.toolset = "unknown".to_string();
        assert!(store.create(&config, bad).is_err());

        let mut delegation = AgentProfile::new("delegator", "x");
        delegation.toolset = "read_only".to_string();
        delegation.allowed_tools = vec!["delegate_agents".to_string()];
        assert!(store.create(&config, delegation).is_err());

        let mut widening = AgentProfile::new("widener", "x");
        widening.toolset = "read_only".to_string();
        widening.allowed_tools = vec!["write_file".to_string()];
        let err = store.create(&config, widening.clone()).unwrap_err();
        assert!(err.contains("exceeds toolset"), "{err}");

        let mut bad_model = AgentProfile::new("modeler", "x");
        bad_model.model = Some("unauthorized-model".to_string());
        let err = store.create(&config, bad_model).unwrap_err();
        assert!(err.contains("allowed_models"), "{err}");

        let mut traversal = AgentProfile::new("walker", "x");
        traversal.workspace_subdir = Some("../escape".to_string());
        assert!(store.create(&config, traversal).is_err());

        let mut bad_namespace = AgentProfile::new("ns", "x");
        bad_namespace.memory_namespace = Some("Bad/NS".to_string());
        assert!(store.create(&config, bad_namespace).is_err());

        let mut too_long = AgentProfile::new("long", "x");
        too_long.instructions = "a".repeat(MAX_PROFILE_INSTRUCTIONS_BYTES + 1);
        assert!(store.create(&config, too_long).is_err());

        // Invalid persisted policy is refused at run time (fail closed).
        let mut persisted_bad = AgentProfile::new("broken", "x");
        persisted_bad.toolset = "reviewer".to_string();
        store.create(&config, persisted_bad).unwrap();
        let path = store.profile_path("broken");
        let text = std::fs::read_to_string(&path).unwrap();
        let broken = text.replace("\"toolset\":\"reviewer\"", "\"toolset\":\"evil\"");
        std::fs::write(&path, broken).unwrap();
        let err = store.resolve_for_run(&config, "broken").unwrap_err();
        assert!(err.contains("unknown toolset"), "{err}");
    }

    #[test]
    fn profiles_isolate_memory_namespaces_and_limits() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path(), "");
        let store = ProfileStore::new(&config.data_dir).unwrap();
        let researcher = store.get("researcher").unwrap().unwrap();
        let reviewer = store.get("reviewer").unwrap().unwrap();
        assert_eq!(researcher.memory_namespace.as_deref(), Some("researcher"));
        assert_eq!(reviewer.memory_namespace.as_deref(), Some("reviewer"));
        assert_ne!(researcher.memory_namespace, reviewer.memory_namespace);
        assert_ne!(researcher.toolset, reviewer.toolset);
        assert_eq!(researcher.max_turns, 4);
        assert_eq!(reviewer.max_turns, 4);

        // A run request with profile inherits its toolset and rejects widening.
        let request = DelegateRequest {
            name: "r".to_string(),
            task: "investigate".to_string(),
            toolset: AgentToolset::ReadOnly,
            profile: Some("researcher".to_string()),
            ..DelegateRequest::default()
        };
        let (resolved, run) = store.apply_to_request(&config, &request).unwrap();
        assert_eq!(resolved.toolset, AgentToolset::Research);
        let run = run.unwrap();
        assert_eq!(run.name, "researcher");
        assert_eq!(run.memory_namespace.as_deref(), Some("researcher"));

        let widening = DelegateRequest {
            name: "r".to_string(),
            task: "investigate".to_string(),
            toolset: AgentToolset::Engineering,
            explicit_toolset: true,
            profile: Some("researcher".to_string()),
            ..DelegateRequest::default()
        };
        let err = store.apply_to_request(&config, &widening).unwrap_err();
        assert!(err.contains("conflicts"), "{err}");

        let missing = DelegateRequest {
            profile: Some("nobody".to_string()),
            ..DelegateRequest::default()
        };
        assert!(store.apply_to_request(&config, &missing).is_err());
    }

    #[test]
    fn links_persist_bounded_and_disabled_background_does_not_start() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path(), "");
        let store = ProfileStore::new(&config.data_dir).unwrap();
        let reference = result_reference("task-1", "researcher");
        assert_eq!(reference, "agent://task-1/researcher");
        store
            .record_link("researcher", "task-1", "session-1", &reference, "ok")
            .unwrap();
        store
            .record_link(
                "reviewer",
                "task-2",
                "session-2",
                "agent://task-2/reviewer",
                "ok",
            )
            .unwrap();
        let store2 = ProfileStore::new(&config.data_dir).unwrap();
        let links = store2.links().unwrap();
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].result_ref, reference);
        assert!(links.iter().all(|link| !link.result_ref.contains('\n')));

        let mut background = AgentProfile::new("worker", "background role");
        background.toolset = "reviewer".to_string();
        background.background = true;
        let created = store.create(&config, background).unwrap();
        assert!(created.can_autostart());
        let disabled = store.set_enabled(&config, "worker", false).unwrap();
        assert!(!disabled.can_autostart());
        // Restart preserves the disabled state and links; disabled job does not start.
        let store3 = ProfileStore::new(&config.data_dir).unwrap();
        assert!(!store3.get("worker").unwrap().unwrap().can_autostart());
        assert_eq!(store3.links().unwrap().len(), 2);
    }

    #[test]
    fn cli_controls_list_create_inspect_update_disable() {
        use crate::cli::ProfilesCommand;
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path(), "");
        let paths = RuntimePaths::from_config(&config);
        let created = run_cli_command(
            &config,
            &paths,
            &ProfilesCommand::Create {
                name: "tester".to_string(),
                instructions: "Run the test suite and summarize failures.".to_string(),
                toolset: Some("reviewer".to_string()),
                model: Some("child-model".to_string()),
                provider: None,
                tools: vec!["read_file".to_string()],
                memory_namespace: Some("tester".to_string()),
                workspace_subdir: None,
                max_turns: Some(4),
                max_tool_calls: Some(8),
                max_output_bytes: None,
                description: Some("test reviewer".to_string()),
                background: false,
            },
        )
        .unwrap();
        assert!(
            created[0].contains("created profile tester v1"),
            "{created:?}"
        );

        let updated = run_cli_command(
            &config,
            &paths,
            &ProfilesCommand::Update {
                name: "tester".to_string(),
                instructions: Some("Run tests, report failures precisely.".to_string()),
                toolset: None,
                model: None,
                provider: None,
                tools: Vec::new(),
                memory_namespace: None,
                workspace_subdir: None,
                max_turns: Some(3),
                max_tool_calls: None,
                max_output_bytes: None,
                description: None,
            },
        )
        .unwrap();
        assert!(updated[0].contains("v2"), "{updated:?}");

        let shown = run_cli_command(
            &config,
            &paths,
            &ProfilesCommand::Show {
                name: "tester".to_string(),
            },
        )
        .unwrap();
        assert!(shown.iter().any(|line| line == "version: 2"));
        assert!(shown.iter().any(|line| line.contains("max_turns=3")));

        let disabled = run_cli_command(
            &config,
            &paths,
            &ProfilesCommand::Disable {
                name: "tester".to_string(),
            },
        )
        .unwrap();
        assert!(disabled[0].contains("disabled profile tester v3"));

        let listed = run_cli_command(&config, &paths, &ProfilesCommand::List).unwrap();
        let line = listed
            .iter()
            .find(|line| line.starts_with("tester\t"))
            .unwrap();
        assert!(line.contains("v3"), "{line}");
        assert!(line.contains("enabled=false"), "{line}");
        assert!(line.contains("valid=true"), "{line}");

        let err = run_cli_command(
            &config,
            &paths,
            &ProfilesCommand::Create {
                name: "tester".to_string(),
                instructions: "dup".to_string(),
                toolset: None,
                model: None,
                provider: None,
                tools: Vec::new(),
                memory_namespace: None,
                workspace_subdir: None,
                max_turns: None,
                max_tool_calls: None,
                max_output_bytes: None,
                description: None,
                background: false,
            },
        )
        .unwrap_err();
        assert!(err.contains("already exists"), "{err}");

        let links = run_cli_command(&config, &paths, &ProfilesCommand::Links).unwrap();
        assert!(links.is_empty());
    }

    #[test]
    fn two_roles_cooperate_with_separate_contexts_and_result_refs() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path(), "");
        let paths = RuntimePaths::from_config(&config);
        let store = ProfileStore::new(&config.data_dir).unwrap();
        let make = |profile: &str, name: &str, task: &str| {
            let request = DelegateRequest {
                name: name.to_string(),
                task: task.to_string(),
                profile: Some(profile.to_string()),
                ..DelegateRequest::default()
            };
            let (resolved, run) = store.apply_to_request(&config, &request).unwrap();
            let spec = crate::subagent_tool::subagent_spec_from_resolved(
                &config,
                &resolved,
                None,
                run.as_ref(),
            )
            .unwrap();
            let context = crate::subagent_tool::prepare_child_context(
                &config,
                &paths,
                name,
                &spec,
                &crate::approvals::WriteGate::Denied,
            )
            .unwrap();
            (spec, context)
        };
        let (research_spec, research_ctx) = make("researcher", "r", "find facts");
        let (review_spec, review_ctx) = make("reviewer", "v", "review code");
        assert_eq!(research_spec.toolset, AgentToolset::Research);
        assert_eq!(review_spec.toolset, AgentToolset::Reviewer);
        assert_ne!(research_spec.system_prompt, review_spec.system_prompt);
        assert_ne!(research_ctx.workspace_root, review_ctx.workspace_root);
        assert_ne!(research_ctx.paths.memory_dir, review_ctx.paths.memory_dir);
        assert_ne!(research_ctx.session_id, review_ctx.session_id);
        assert_ne!(research_ctx.config.data_dir, review_ctx.config.data_dir);
        assert!(research_ctx
            .paths
            .memory_dir
            .ends_with("agent-memory/researcher"));
        assert!(review_ctx
            .paths
            .memory_dir
            .ends_with("agent-memory/reviewer"));
        let ref_a = result_reference("task-9", "r");
        let ref_b = result_reference("task-9", "v");
        assert_ne!(ref_a, ref_b);
        assert!(ref_a.len() <= 160 && !ref_a.contains('\n'));
    }

    #[test]
    fn disabled_profile_is_refused_before_any_child_starts() {
        let tmp = tempfile::tempdir().unwrap();
        let config = test_config(tmp.path(), "");
        let paths = RuntimePaths::from_config(&config);
        let store = ProfileStore::new(&config.data_dir).unwrap();
        store.set_enabled(&config, "reviewer", false).unwrap();
        let request = DelegateRequest {
            name: "rev".to_string(),
            task: "review".to_string(),
            profile: Some("reviewer".to_string()),
            ..DelegateRequest::default()
        };
        let err = crate::orchestra_tool::build_plan_from_requests_with_profiles(
            &config,
            &paths,
            vec![request],
        )
        .unwrap_err();
        assert!(err.contains("disabled"), "{err}");
        assert!(!tmp.path().join("work").exists());
    }
}
