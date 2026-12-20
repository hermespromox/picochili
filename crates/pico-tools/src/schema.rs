//! Typed tool schemas, argument validation and canonical argument digests.
//!
//! Every argument struct uses `deny_unknown_fields`, is checked against the
//! 16 KiB serialized-argument cap before dispatch, and produces a canonical
//! JSON encoding whose SHA-256 digest binds an approval to the exact arguments.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::policy::Capability;

/// Hard cap on the serialized arguments of one tool call (spec section 2).
pub const MAX_ARGS_BYTES: usize = 16 * 1024;

/// Default and maximum number of bytes a `read_file` call may return.
pub const DEFAULT_READ_MAX_BYTES: u32 = 16 * 1024;
/// Largest `read_file` window a caller may request.
pub const MAX_READ_BYTES: u32 = 16 * 1024;
/// Default number of directory entries returned by `list_dir`.
pub const DEFAULT_LIST_LIMIT: u32 = 100;
/// Largest number of directory entries returned by `list_dir`.
pub const MAX_LIST_LIMIT: u32 = 512;
/// Default number of search hits returned by `session_search`.
pub const DEFAULT_SEARCH_LIMIT: u32 = 10;
/// Largest number of search hits returned by `session_search`.
pub const MAX_SEARCH_LIMIT: u32 = 50;
/// Longest query accepted by `session_search`.
pub const MAX_QUERY_BYTES: usize = 1024;
/// Longest relative path accepted in any path argument.
pub const MAX_PATH_BYTES: usize = 1024;

/// The tools exposed by the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolName {
    ReadFile,
    ListDir,
    SessionSearch,
    Status,
    WriteFile,
    PatchFile,
}

impl ToolName {
    pub const ALL: [ToolName; 6] = [
        ToolName::ReadFile,
        ToolName::ListDir,
        ToolName::SessionSearch,
        ToolName::Status,
        ToolName::WriteFile,
        ToolName::PatchFile,
    ];

    /// Tools registered first in Phase 3 (`P3.3`).
    pub const READ_ONLY: [ToolName; 4] = [
        ToolName::ReadFile,
        ToolName::ListDir,
        ToolName::SessionSearch,
        ToolName::Status,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ToolName::ReadFile => "read_file",
            ToolName::ListDir => "list_dir",
            ToolName::SessionSearch => "session_search",
            ToolName::Status => "status",
            ToolName::WriteFile => "write_file",
            ToolName::PatchFile => "patch_file",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "read_file" => Some(ToolName::ReadFile),
            "list_dir" => Some(ToolName::ListDir),
            "session_search" => Some(ToolName::SessionSearch),
            "status" => Some(ToolName::Status),
            "write_file" => Some(ToolName::WriteFile),
            "patch_file" => Some(ToolName::PatchFile),
            _ => None,
        }
    }

    /// The single capability this tool exercises. Rules are `(tool, capability)`
    /// pairs; a tool only ever uses its own declared capability.
    pub fn capability(self) -> Capability {
        match self {
            ToolName::ReadFile => Capability::Read,
            ToolName::ListDir => Capability::List,
            ToolName::SessionSearch => Capability::Search,
            ToolName::Status => Capability::Status,
            ToolName::WriteFile => Capability::Write,
            ToolName::PatchFile => Capability::Write,
        }
    }

    pub fn is_mutating(self) -> bool {
        matches!(self, ToolName::WriteFile | ToolName::PatchFile)
    }

    /// Mutating tools always require a local approval in addition to a grant.
    pub fn requires_approval(self) -> bool {
        self.is_mutating()
    }
}

impl fmt::Display for ToolName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn default_read_max_bytes() -> u32 {
    DEFAULT_READ_MAX_BYTES
}

fn default_list_limit() -> u32 {
    DEFAULT_LIST_LIMIT
}

fn default_list_path() -> String {
    ".".to_string()
}

fn default_search_limit() -> u32 {
    DEFAULT_SEARCH_LIMIT
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadFileArgs {
    pub path: String,
    #[serde(default)]
    pub offset: u64,
    #[serde(default = "default_read_max_bytes")]
    pub max_bytes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListDirArgs {
    #[serde(default = "default_list_path")]
    pub path: String,
    #[serde(default = "default_list_limit")]
    pub limit: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionSearchArgs {
    pub query: String,
    #[serde(default = "default_search_limit")]
    pub limit: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusArgs {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteFileArgs {
    pub path: String,
    pub content: String,
    /// SHA-256 of the file that must already exist. `None` means create-only:
    /// the target must not exist yet.
    #[serde(default)]
    pub preimage_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchFileArgs {
    pub path: String,
    /// Exact text that must occur exactly once in the current file.
    pub old: String,
    /// Replacement text.
    pub new: String,
    /// SHA-256 of the current file contents before patching.
    pub preimage_sha256: String,
}

/// A validated tool call's arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidatedArgs {
    ReadFile(ReadFileArgs),
    ListDir(ListDirArgs),
    SessionSearch(SessionSearchArgs),
    Status(StatusArgs),
    WriteFile(WriteFileArgs),
    PatchFile(PatchFileArgs),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaError {
    UnknownTool(String),
    ArgsTooLarge {
        size: usize,
        max: usize,
    },
    InvalidJson(String),
    UnknownField {
        tool: ToolName,
        field: String,
    },
    InvalidArgument {
        tool: ToolName,
        field: &'static str,
        reason: &'static str,
    },
}

impl fmt::Display for SchemaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SchemaError::UnknownTool(name) => write!(f, "unknown tool: {name}"),
            SchemaError::ArgsTooLarge { size, max } => {
                write!(f, "serialized arguments are {size} bytes, limit is {max}")
            }
            SchemaError::InvalidJson(msg) => write!(f, "invalid arguments: {msg}"),
            SchemaError::UnknownField { tool, field } => {
                write!(f, "unknown field `{field}` for tool `{tool}`")
            }
            SchemaError::InvalidArgument {
                tool,
                field,
                reason,
            } => {
                write!(f, "invalid `{field}` for tool `{tool}`: {reason}")
            }
        }
    }
}

impl std::error::Error for SchemaError {}

impl ValidatedArgs {
    pub fn tool(&self) -> ToolName {
        match self {
            ValidatedArgs::ReadFile(_) => ToolName::ReadFile,
            ValidatedArgs::ListDir(_) => ToolName::ListDir,
            ValidatedArgs::SessionSearch(_) => ToolName::SessionSearch,
            ValidatedArgs::Status(_) => ToolName::Status,
            ValidatedArgs::WriteFile(_) => ToolName::WriteFile,
            ValidatedArgs::PatchFile(_) => ToolName::PatchFile,
        }
    }

    /// Canonical serialized arguments used for the approval digest. The serde
    /// structs are fixed-field and serialized in declaration order, so this is
    /// deterministic for identical arguments.
    pub fn canonical_json(&self) -> String {
        let value = match self {
            ValidatedArgs::ReadFile(a) => serde_json::to_value(a),
            ValidatedArgs::ListDir(a) => serde_json::to_value(a),
            ValidatedArgs::SessionSearch(a) => serde_json::to_value(a),
            ValidatedArgs::Status(a) => serde_json::to_value(a),
            ValidatedArgs::WriteFile(a) => serde_json::to_value(a),
            ValidatedArgs::PatchFile(a) => serde_json::to_value(a),
        };
        // Serialization of these structs cannot fail; fall back to empty object.
        value
            .and_then(|v| serde_json::to_string(&v))
            .unwrap_or_else(|_| "{}".to_string())
    }

    /// SHA-256 over the canonical argument encoding.
    pub fn digest(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(self.canonical_json().as_bytes());
        hasher.finalize().into()
    }

    pub fn digest_hex(&self) -> String {
        hex(&self.digest())
    }

    pub fn byte_len(&self) -> usize {
        self.canonical_json().len()
    }
}

/// A tool's static registry entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSpec {
    pub name: ToolName,
    pub description: &'static str,
    pub capability: Capability,
    pub mutating: bool,
    pub requires_approval: bool,
    /// Top-level argument field names accepted by the tool.
    pub arg_fields: &'static [&'static str],
}

/// Registry of available tools. Phase 3 registers the read-only tools first and
/// adds the workspace mutators behind explicit registration.
#[derive(Debug, Clone, Default)]
pub struct ToolRegistry {
    specs: BTreeMap<ToolName, ToolSpec>,
}

impl ToolRegistry {
    /// Registry with only `read_file`, `list_dir`, `session_search` and `status`.
    pub fn read_only() -> Self {
        let mut registry = Self::default();
        for spec in [
            ToolSpec {
                name: ToolName::ReadFile,
                description: "Read a UTF-8 text file inside the workspace, bounded by 16 KiB.",
                capability: Capability::Read,
                mutating: false,
                requires_approval: false,
                arg_fields: &["path", "offset", "max_bytes"],
            },
            ToolSpec {
                name: ToolName::ListDir,
                description: "List entries of a workspace directory, capped in count.",
                capability: Capability::List,
                mutating: false,
                requires_approval: false,
                arg_fields: &["path", "limit"],
            },
            ToolSpec {
                name: ToolName::SessionSearch,
                description: "Search stored session history for keywords.",
                capability: Capability::Search,
                mutating: false,
                requires_approval: false,
                arg_fields: &["query", "limit"],
            },
            ToolSpec {
                name: ToolName::Status,
                description: "Report local agent health and resource status.",
                capability: Capability::Status,
                mutating: false,
                requires_approval: false,
                arg_fields: &[],
            },
        ] {
            registry.specs.insert(spec.name, spec);
        }
        registry
    }

    /// Registry with all Phase 3 tools, including the mutating workspace tools.
    pub fn phase3() -> Self {
        let mut registry = Self::read_only();
        for spec in [
            ToolSpec {
                name: ToolName::WriteFile,
                description: "Create or overwrite a workspace file after a preimage check and local approval.",
                capability: Capability::Write,
                mutating: true,
                requires_approval: true,
                arg_fields: &["path", "content", "preimage_sha256"],
            },
            ToolSpec {
                name: ToolName::PatchFile,
                description: "Replace one exact occurrence in a workspace file after a preimage check and local approval.",
                capability: Capability::Write,
                mutating: true,
                requires_approval: true,
                arg_fields: &["path", "old", "new", "preimage_sha256"],
            },
        ] {
            registry.specs.insert(spec.name, spec);
        }
        registry
    }

    pub fn get(&self, tool: ToolName) -> Option<&ToolSpec> {
        self.specs.get(&tool)
    }

    pub fn contains(&self, tool: ToolName) -> bool {
        self.specs.contains_key(&tool)
    }

    pub fn list(&self) -> Vec<&ToolSpec> {
        self.specs.values().collect()
    }

    /// Decode and validate raw JSON arguments for a registered tool.
    ///
    /// The raw byte length is checked against the 16 KiB cap before parsing so
    /// oversized payloads are rejected before allocating decoded values.
    pub fn validate_call(
        &self,
        tool: ToolName,
        raw_args: &str,
    ) -> Result<ValidatedArgs, SchemaError> {
        if !self.contains(tool) {
            return Err(SchemaError::UnknownTool(tool.as_str().to_string()));
        }
        validate_raw_arguments(tool, raw_args)
    }

    /// Parse a tool name and validate its raw arguments in one step.
    pub fn validate_named_call(
        &self,
        tool_name: &str,
        raw_args: &str,
    ) -> Result<ValidatedArgs, SchemaError> {
        let tool = ToolName::parse(tool_name)
            .ok_or_else(|| SchemaError::UnknownTool(tool_name.to_string()))?;
        self.validate_call(tool, raw_args)
    }
}

/// Validate raw JSON arguments for a tool without consulting a registry.
pub fn validate_raw_arguments(
    tool: ToolName,
    raw_args: &str,
) -> Result<ValidatedArgs, SchemaError> {
    if raw_args.len() > MAX_ARGS_BYTES {
        return Err(SchemaError::ArgsTooLarge {
            size: raw_args.len(),
            max: MAX_ARGS_BYTES,
        });
    }
    let value: serde_json::Value =
        serde_json::from_str(raw_args).map_err(|e| SchemaError::InvalidJson(e.to_string()))?;
    let obj = value
        .as_object()
        .ok_or_else(|| SchemaError::InvalidJson("arguments must be a JSON object".to_string()))?;
    let allowed = spec_fields(tool);
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(SchemaError::UnknownField {
                tool,
                field: key.clone(),
            });
        }
    }

    let args = match tool {
        ToolName::ReadFile => {
            let a: ReadFileArgs = serde_json::from_value(value)
                .map_err(|e| SchemaError::InvalidJson(e.to_string()))?;
            validate_path(tool, &a.path)?;
            if a.max_bytes == 0 || a.max_bytes > MAX_READ_BYTES {
                return Err(SchemaError::InvalidArgument {
                    tool,
                    field: "max_bytes",
                    reason: "must be between 1 and 16384",
                });
            }
            ValidatedArgs::ReadFile(a)
        }
        ToolName::ListDir => {
            let a: ListDirArgs = serde_json::from_value(value)
                .map_err(|e| SchemaError::InvalidJson(e.to_string()))?;
            validate_path(tool, &a.path)?;
            if a.limit == 0 || a.limit > MAX_LIST_LIMIT {
                return Err(SchemaError::InvalidArgument {
                    tool,
                    field: "limit",
                    reason: "must be between 1 and 512",
                });
            }
            ValidatedArgs::ListDir(a)
        }
        ToolName::SessionSearch => {
            let a: SessionSearchArgs = serde_json::from_value(value)
                .map_err(|e| SchemaError::InvalidJson(e.to_string()))?;
            if a.query.is_empty() || a.query.len() > MAX_QUERY_BYTES {
                return Err(SchemaError::InvalidArgument {
                    tool,
                    field: "query",
                    reason: "must be 1..=1024 bytes",
                });
            }
            if a.query.contains('\0') {
                return Err(SchemaError::InvalidArgument {
                    tool,
                    field: "query",
                    reason: "must not contain NUL",
                });
            }
            if a.limit == 0 || a.limit > MAX_SEARCH_LIMIT {
                return Err(SchemaError::InvalidArgument {
                    tool,
                    field: "limit",
                    reason: "must be between 1 and 50",
                });
            }
            ValidatedArgs::SessionSearch(a)
        }
        ToolName::Status => {
            let a: StatusArgs = serde_json::from_value(value)
                .map_err(|e| SchemaError::InvalidJson(e.to_string()))?;
            ValidatedArgs::Status(a)
        }
        ToolName::WriteFile => {
            let a: WriteFileArgs = serde_json::from_value(value)
                .map_err(|e| SchemaError::InvalidJson(e.to_string()))?;
            validate_path(tool, &a.path)?;
            if let Some(digest) = &a.preimage_sha256 {
                validate_digest(tool, "preimage_sha256", digest)?;
            }
            ValidatedArgs::WriteFile(a)
        }
        ToolName::PatchFile => {
            let a: PatchFileArgs = serde_json::from_value(value)
                .map_err(|e| SchemaError::InvalidJson(e.to_string()))?;
            validate_path(tool, &a.path)?;
            validate_digest(tool, "preimage_sha256", &a.preimage_sha256)?;
            if a.old.is_empty() {
                return Err(SchemaError::InvalidArgument {
                    tool,
                    field: "old",
                    reason: "must not be empty",
                });
            }
            ValidatedArgs::PatchFile(a)
        }
    };

    if args.byte_len() > MAX_ARGS_BYTES {
        return Err(SchemaError::ArgsTooLarge {
            size: args.byte_len(),
            max: MAX_ARGS_BYTES,
        });
    }
    Ok(args)
}

fn spec_fields(tool: ToolName) -> &'static [&'static str] {
    match tool {
        ToolName::ReadFile => &["path", "offset", "max_bytes"],
        ToolName::ListDir => &["path", "limit"],
        ToolName::SessionSearch => &["query", "limit"],
        ToolName::Status => &[],
        ToolName::WriteFile => &["path", "content", "preimage_sha256"],
        ToolName::PatchFile => &["path", "old", "new", "preimage_sha256"],
    }
}

fn validate_path(tool: ToolName, path: &str) -> Result<(), SchemaError> {
    if path.is_empty() {
        return Err(SchemaError::InvalidArgument {
            tool,
            field: "path",
            reason: "must not be empty",
        });
    }
    if path.len() > MAX_PATH_BYTES {
        return Err(SchemaError::InvalidArgument {
            tool,
            field: "path",
            reason: "must be at most 1024 bytes",
        });
    }
    if path.contains('\0') {
        return Err(SchemaError::InvalidArgument {
            tool,
            field: "path",
            reason: "must not contain NUL",
        });
    }
    Ok(())
}

fn validate_digest(tool: ToolName, field: &'static str, digest: &str) -> Result<(), SchemaError> {
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(SchemaError::InvalidArgument {
            tool,
            field,
            reason: "must be a 64-character hex SHA-256 digest",
        });
    }
    Ok(())
}

/// Lowercase hex encoding of a byte slice.
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

/// SHA-256 of `bytes` as lowercase hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex(&hasher.finalize())
}
