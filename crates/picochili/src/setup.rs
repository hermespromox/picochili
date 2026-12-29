//! `picochili setup`: interactive setup wizard with injectable I/O.
//!
//! The wizard collects provider, model, key, Telegram, tool and web UI choices,
//! validates the resulting configuration in memory, writes the config and
//! secret files atomically with mode 0600, and finally runs the doctor report.
//! Any validation failure or user abort happens before any file is written.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use crate::config::{Config, DEFAULT_CODEX_BASE_URL, DEFAULT_CODEX_MODEL};
use crate::paths::{default_config_path, default_data_dir, now_unix};

/// Provider presets offered by the wizard (validated against pico-wire).
pub const PRESET_CHOICES: &[&str] = &[
    "deepseek",
    "openrouter",
    "xai",
    "groq",
    "mistral",
    "together",
    "ollama",
    "lmstudio",
    "nous",
    "openai-codex",
];

/// Injectable prompt I/O used by the wizard and tests.
pub trait SetupIo {
    /// Write text (prompt or message).
    fn write(&mut self, text: &str) -> Result<(), String>;
    /// Prompt for and read one line. EOF is an abort error.
    fn read_line(&mut self, prompt: &str) -> Result<String, String>;
}

/// Standard stdin/stdout implementation.
pub struct StdioIo;

impl SetupIo for StdioIo {
    fn write(&mut self, text: &str) -> Result<(), String> {
        std::io::stdout()
            .write_all(text.as_bytes())
            .map_err(|e| format!("stdout: {e}"))?;
        std::io::stdout()
            .flush()
            .map_err(|e| format!("stdout: {e}"))
    }

    fn read_line(&mut self, prompt: &str) -> Result<String, String> {
        self.write(prompt)?;
        let mut line = String::new();
        let read = std::io::stdin()
            .lock()
            .read_line(&mut line)
            .map_err(|e| format!("stdin: {e}"))?;
        if read == 0 {
            return Err("aborted: end of input".to_string());
        }
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    }
}

fn escape_toml(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

fn quote(text: &str) -> String {
    format!("\"{}\"", escape_toml(text))
}

fn env_or(env: &dyn Fn(&str) -> Option<String>, key: &str, default: &str) -> String {
    env(key)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn env_flag(env: &dyn Fn(&str) -> Option<String>, key: &str) -> bool {
    matches!(
        env(key)
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

/// Like `env_flag` but an unset variable falls back to `default` instead of
/// `false` (keeps non-interactive setup aligned with `Config::default()`).
fn env_flag_or(env: &dyn Fn(&str) -> Option<String>, key: &str, default: bool) -> bool {
    match env(key) {
        Some(_) => env_flag(env, key),
        None => default,
    }
}

fn parse_bool(value: &str, default: bool) -> bool {
    match value.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" | "true" | "1" | "on" => true,
        "n" | "no" | "false" | "0" | "off" => false,
        "" => default,
        _ => default,
    }
}

fn default_model_for(preset: &str) -> &'static str {
    match preset {
        "deepseek" => "deepseek-chat",
        "openrouter" => "deepseek/deepseek-v4.1-flash-1214",
        "xai" => "grok-4",
        "groq" => "llama-3.3-70b-versatile",
        "mistral" => "mistral-large-latest",
        "together" => "meta-llama/Llama-3.3-70B-Instruct-Turbo",
        "ollama" => "llama3.1",
        "lmstudio" => "local-model",
        "nous" => "hermes-4-405b",
        "openai-codex" => DEFAULT_CODEX_MODEL,
        _ => "gpt-4o-mini",
    }
}

struct Wizard {
    non_interactive: bool,
}

struct Answers {
    data_dir: PathBuf,
    workspace: PathBuf,
    preset: String,
    kind: String,
    base_url: String,
    model: String,
    key_file: PathBuf,
    key_env: Option<String>,
    api_key: Option<String>,
    telegram_enabled: bool,
    telegram_token_file: PathBuf,
    telegram_token: Option<String>,
    telegram_owner_id: i64,
    telegram_chat_id: i64,
    web_enabled: bool,
    terminal_enabled: bool,
    ssh_enabled: bool,
    ssh_known_hosts: Option<PathBuf>,
    ssh_key_file: Option<PathBuf>,
    webui_enabled: bool,
    webui_secret_file: Option<PathBuf>,
    webui_secret_value: Option<String>,
    webui_bind: String,
    webui_path: String,
    webui_title: String,
}

impl Wizard {
    fn ask(
        &self,
        io: &mut dyn SetupIo,
        env: &dyn Fn(&str) -> Option<String>,
        env_key: &str,
        prompt: &str,
        default: &str,
    ) -> Result<String, String> {
        if self.non_interactive {
            return Ok(env_or(env, env_key, default));
        }
        let suffix = if default.is_empty() {
            format!("{prompt}: ")
        } else {
            format!("{prompt} [{default}]: ")
        };
        let answer = io.read_line(&suffix)?;
        let trimmed = answer.trim();
        if trimmed.is_empty() {
            Ok(default.to_string())
        } else {
            Ok(trimmed.to_string())
        }
    }

    fn ask_bool(
        &self,
        io: &mut dyn SetupIo,
        env: &dyn Fn(&str) -> Option<String>,
        env_key: &str,
        prompt: &str,
        default: bool,
    ) -> Result<bool, String> {
        if self.non_interactive {
            return Ok(env_flag_or(env, env_key, default));
        }
        let hint = if default { "Y/n" } else { "y/N" };
        let answer = io.read_line(&format!("{prompt} [{hint}]: "))?;
        Ok(parse_bool(&answer, default))
    }

    fn ask_secret(
        &self,
        io: &mut dyn SetupIo,
        env: &dyn Fn(&str) -> Option<String>,
        env_key: &str,
        prompt: &str,
    ) -> Result<String, String> {
        if self.non_interactive {
            return Ok(env(env_key).unwrap_or_default().trim().to_string());
        }
        // Input is never echoed back or printed by the wizard.
        Ok(io.read_line(&format!("{prompt}: "))?.trim().to_string())
    }

    fn collect(
        &self,
        io: &mut dyn SetupIo,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Answers, String> {
        let data_dir = PathBuf::from(self.ask(
            io,
            env,
            "PICOCHILI_DATA_DIR",
            "data directory",
            &default_data_dir().display().to_string(),
        )?);
        let workspace_default = data_dir.join("workspace");
        let workspace = PathBuf::from(self.ask(
            io,
            env,
            "PICOCHILI_WORKSPACE",
            "workspace directory",
            &workspace_default.display().to_string(),
        )?);

        if !self.non_interactive {
            io.write(&format!(
                "provider presets: {}\n",
                PRESET_CHOICES.join(", ")
            ))?;
        }
        let preset = self
            .ask(io, env, "PICOCHILI_PRESET", "provider preset", "deepseek")?
            .to_ascii_lowercase();
        let is_codex = preset == "openai-codex";
        let (kind, preset_url) = if is_codex {
            (
                "openai-codex".to_string(),
                DEFAULT_CODEX_BASE_URL.to_string(),
            )
        } else {
            let url = pico_wire::presets::openai_compatible_preset(&preset)
                .ok_or_else(|| format!("unknown provider preset `{preset}`"))?;
            ("openai-compatible".to_string(), url.to_string())
        };
        let base_url = self.ask(
            io,
            env,
            "PICOCHILI_BASE_URL",
            "provider base_url",
            &preset_url,
        )?;
        let model_default = default_model_for(&preset);
        let model = self.ask(io, env, "PICOCHILI_MODEL", "model", model_default)?;
        if model.trim().is_empty() {
            return Err("model must not be empty".to_string());
        }

        let key_default = data_dir
            .join("secrets")
            .join("provider-key")
            .display()
            .to_string();
        let key_file = PathBuf::from(self.ask(
            io,
            env,
            "PICOCHILI_KEY_FILE",
            "provider key file",
            &key_default,
        )?);
        let env_key_name = if self.non_interactive {
            env("PICOCHILI_KEY_ENV")
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        } else {
            let name = self.ask_secret(
                io,
                env,
                "PICOCHILI_KEY_ENV",
                "API key env var name (leave empty to store a key in a 0600 file)",
            )?;
            if name.is_empty() {
                None
            } else {
                Some(name)
            }
        };
        let mut api_key = None;
        let key_env;
        if let Some(name) = env_key_name {
            if name
                .chars()
                .any(|c| !(c.is_ascii_alphanumeric() || c == '_'))
                || !name
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            {
                return Err(format!("invalid environment variable name `{name}`"));
            }
            key_env = Some(name);
        } else {
            key_env = None;
            let key = self.ask_secret(
                io,
                env,
                "PICOCHILI_API_KEY",
                "API key (input is not echoed)",
            )?;
            if key.is_empty() && !is_codex {
                return Err(
                    "API key is required (or set an API key env var name, or use preset openai-codex)"
                        .to_string(),
                );
            }
            if !key.is_empty() {
                api_key = Some(key);
            }
        }

        let telegram_enabled = self.ask_bool(
            io,
            env,
            "PICOCHILI_ENABLE_TELEGRAM",
            "Enable Telegram?",
            false,
        )?;
        let (telegram_token_file, telegram_token, telegram_owner_id, telegram_chat_id) =
            if telegram_enabled {
                let token_file = PathBuf::from(self.ask(
                    io,
                    env,
                    "PICOCHILI_TELEGRAM_TOKEN_FILE",
                    "Telegram bot token file",
                    &data_dir.join("telegram-token").display().to_string(),
                )?);
                let token = self.ask_secret(
                    io,
                    env,
                    "PICOCHILI_TELEGRAM_TOKEN",
                    "Telegram bot token (optional if token file already exists)",
                )?;
                let owner_id = self
                    .ask(
                        io,
                        env,
                        "PICOCHILI_TELEGRAM_OWNER_ID",
                        "Telegram owner id",
                        "1",
                    )?
                    .parse::<i64>()
                    .map_err(|_| "Telegram owner id must be an integer".to_string())?;
                let chat_id = self
                    .ask(
                        io,
                        env,
                        "PICOCHILI_TELEGRAM_CHAT_ID",
                        "Telegram chat id",
                        "1",
                    )?
                    .parse::<i64>()
                    .map_err(|_| "Telegram chat id must be an integer".to_string())?;
                (
                    token_file,
                    if token.is_empty() { None } else { Some(token) },
                    owner_id,
                    chat_id,
                )
            } else {
                (
                    PathBuf::from(env_or(
                        env,
                        "PICOCHILI_TELEGRAM_TOKEN_FILE",
                        &data_dir.join("telegram-token").display().to_string(),
                    )),
                    None,
                    1,
                    1,
                )
            };

        let web_enabled = self.ask_bool(
            io,
            env,
            "PICOCHILI_ENABLE_WEB",
            "Enable web tools (fetch/search)?",
            false,
        )?;
        // Default matches `Config::default()` (`tools.terminal.enabled = true`):
        // the wizard must not silently write `enabled = false`.
        let terminal_enabled = self.ask_bool(
            io,
            env,
            "PICOCHILI_ENABLE_TERMINAL",
            "Enable sandboxed terminal tool?",
            true,
        )?;
        let ssh_enabled =
            self.ask_bool(io, env, "PICOCHILI_ENABLE_SSH", "Enable SSH tool?", false)?;
        let (ssh_known_hosts, ssh_key_file) = if ssh_enabled {
            let known = PathBuf::from(self.ask(
                io,
                env,
                "PICOCHILI_SSH_KNOWN_HOSTS",
                "SSH known_hosts file",
                "/etc/picochili/known_hosts",
            )?);
            let key = PathBuf::from(self.ask(
                io,
                env,
                "PICOCHILI_SSH_KEY_FILE",
                "SSH private key file",
                "/etc/picochili/id_ed25519",
            )?);
            (Some(known), Some(key))
        } else {
            (None, None)
        };

        let webui_enabled = self.ask_bool(
            io,
            env,
            "PICOCHILI_ENABLE_WEBUI",
            "Enable local web UI?",
            false,
        )?;
        let (webui_secret_file, webui_secret_value, webui_bind, webui_path, webui_title) =
            if webui_enabled {
                let secret_file = PathBuf::from(self.ask(
                    io,
                    env,
                    "PICOCHILI_WEBUI_SECRET_FILE",
                    "Web UI secret file",
                    &data_dir.join("webui-secret").display().to_string(),
                )?);
                let secret_value = self.ask_secret(
                    io,
                    env,
                    "PICOCHILI_WEBUI_SECRET",
                    "Web UI shared secret (leave empty to auto-generate)",
                )?;
                let bind = self.ask(
                    io,
                    env,
                    "PICOCHILI_WEBUI_BIND",
                    "Web UI bind address",
                    "127.0.0.1:8790",
                )?;
                let path = self.ask(io, env, "PICOCHILI_WEBUI_PATH", "Web UI path", "/")?;
                let title = self.ask(
                    io,
                    env,
                    "PICOCHILI_WEBUI_TITLE",
                    "Web UI title",
                    "PicoChili",
                )?;
                (
                    Some(secret_file),
                    if secret_value.is_empty() {
                        None
                    } else {
                        Some(secret_value)
                    },
                    bind,
                    path,
                    title,
                )
            } else {
                (
                    None,
                    None,
                    "127.0.0.1:8790".to_string(),
                    "/".to_string(),
                    "PicoChili".to_string(),
                )
            };

        Ok(Answers {
            data_dir,
            workspace,
            preset,
            kind,
            base_url,
            model,
            key_file,
            key_env,
            api_key,
            telegram_enabled,
            telegram_token_file,
            telegram_token,
            telegram_owner_id,
            telegram_chat_id,
            web_enabled,
            terminal_enabled,
            ssh_enabled,
            ssh_known_hosts,
            ssh_key_file,
            webui_enabled,
            webui_secret_file,
            webui_secret_value,
            webui_bind,
            webui_path,
            webui_title,
        })
    }
}

fn render_config(answers: &Answers, output: &Path) -> String {
    let mut out = String::new();
    out.push_str("schema_version = 1\n");
    out.push_str(&format!(
        "data_dir = {}\n",
        quote(&answers.data_dir.display().to_string())
    ));
    out.push_str(&format!(
        "workspace = {}\n",
        quote(&answers.workspace.display().to_string())
    ));
    out.push_str("\n[provider]\n");
    out.push_str(&format!("kind = {}\n", quote(&answers.kind)));
    out.push_str(&format!("base_url = {}\n", quote(&answers.base_url)));
    out.push_str(&format!("model = {}\n", quote(&answers.model)));
    out.push_str(&format!(
        "key_file = {}\n",
        quote(&answers.key_file.display().to_string())
    ));
    if !answers.preset.is_empty() {
        out.push_str(&format!("preset = {}\n", quote(&answers.preset)));
    }
    if let Some(key_env) = &answers.key_env {
        out.push_str(&format!("key_env = {}\n", quote(key_env)));
    }
    out.push_str("context_tokens = 8192\n");
    out.push_str("reserve_output_tokens = 1024\n");
    out.push_str("\n[telegram]\n");
    out.push_str(&format!(
        "token_file = {}\n",
        quote(&answers.telegram_token_file.display().to_string())
    ));
    out.push_str(&format!("owner_id = {}\n", answers.telegram_owner_id));
    out.push_str(&format!("chat_id = {}\n", answers.telegram_chat_id));
    out.push_str("\n[limits]\n");
    out.push_str("active_turns = 1\n");
    out.push_str("queue_depth = 4\n");
    out.push_str("turn_timeout_secs = 15\n");
    out.push_str("max_calls = 4\n");
    out.push_str("storage_mib = 4\n");
    if answers.web_enabled {
        out.push_str("\n[tools.web]\nenabled = true\nsearch = \"none\"\n");
    } else {
        out.push_str("\n[tools.web]\nenabled = false\n");
    }
    if answers.terminal_enabled {
        out.push_str("\n[tools.terminal]\nenabled = true\nshell = true\n");
    } else {
        out.push_str("\n[tools.terminal]\nenabled = false\nshell = false\n");
    }
    if answers.ssh_enabled {
        out.push_str("\n[tools.ssh]\nenabled = true\n");
        if let Some(path) = &answers.ssh_known_hosts {
            out.push_str(&format!(
                "known_hosts_file = {}\n",
                quote(&path.display().to_string())
            ));
        }
        if let Some(path) = &answers.ssh_key_file {
            out.push_str(&format!(
                "key_file = {}\n",
                quote(&path.display().to_string())
            ));
        }
    }
    if answers.webui_enabled {
        out.push_str("\n[webui]\nenabled = true\n");
        if let Some(path) = &answers.webui_secret_file {
            out.push_str(&format!(
                "secret_file = {}\n",
                quote(&path.display().to_string())
            ));
        }
        out.push_str(&format!("bind = {}\n", quote(&answers.webui_bind)));
        out.push_str(&format!("path = {}\n", quote(&answers.webui_path)));
        out.push_str(&format!("title = {}\n", quote(&answers.webui_title)));
    }
    if let Some(parent) = output.parent() {
        out.push_str(&format!(
            "# generated by picochili setup in {}\n",
            parent.display()
        ));
    }
    out
}

fn write_secret_file(path: &Path, secret: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let mut bytes = secret.as_bytes().to_vec();
    bytes.push(b'\n');
    pico_store::fsutil::atomic_write(path, &bytes)
        .map_err(|e| format!("write secret {}: {e}", path.display()))
}

fn generated_secret() -> String {
    let material = format!("{}-{}-picochili-webui", now_unix(), std::process::id());
    pico_tools::schema::sha256_hex(material.as_bytes())
}

/// Run the setup wizard against a config path, writing secrets and config
/// with mode 0600 atomically, then returning doctor report lines.
pub fn run(
    output: Option<PathBuf>,
    non_interactive: bool,
    force: bool,
) -> Result<Vec<String>, String> {
    let mut io = StdioIo;
    let output = output.unwrap_or_else(default_config_path);
    // Resolve relative paths so `atomic_write` always has a real parent directory
    // to fsync (a bare "cfg.toml" would otherwise fail after writing).
    let output = if output.is_absolute() {
        output
    } else {
        std::env::current_dir()
            .map_err(|e| format!("resolve current directory: {e}"))?
            .join(output)
    };
    run_with(&mut io, output, non_interactive, force, &|key| {
        crate::env_compat::var(key)
    })
}

/// Testable setup entry point with injectable I/O and environment lookup.
pub fn run_with(
    io: &mut dyn SetupIo,
    output: PathBuf,
    non_interactive: bool,
    force: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<String>, String> {
    if output.exists() && !force {
        return Err(format!(
            "config {} already exists; pass --force to overwrite",
            output.display()
        ));
    }
    let wizard = Wizard { non_interactive };
    let answers = wizard.collect(io, env)?;
    if !non_interactive {
        let confirm = io.read_line(&format!(
            "Write configuration to {}? [y/N]: ",
            output.display()
        ))?;
        if !parse_bool(&confirm, false) {
            return Err("aborted: no files were written".to_string());
        }
    }
    let config_text = render_config(&answers, &output);
    // Validate everything before touching disk.
    let parsed = Config::parse_str(&config_text)
        .map_err(|e| format!("configuration validation failed: {e}"))?;
    parsed
        .validate_production()
        .map_err(|e| format!("configuration production check failed: {e}"))?;

    // Write secret material first, then the config referencing it.
    if let Some(key) = &answers.api_key {
        write_secret_file(&answers.key_file, key)?;
    }
    if let Some(token) = &answers.telegram_token {
        write_secret_file(&answers.telegram_token_file, token)?;
    }
    if let Some(path) = &answers.webui_secret_file {
        let needs_secret = !path.is_file();
        if needs_secret {
            let value = answers
                .webui_secret_value
                .clone()
                .unwrap_or_else(generated_secret);
            write_secret_file(path, &value)?;
        }
    }
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
    }
    pico_store::fsutil::atomic_write(&output, config_text.as_bytes())
        .map_err(|e| format!("write {}: {e}", output.display()))?;

    let mut lines = vec![
        format!("setup: wrote {}", output.display()),
        format!("setup: telegram_enabled={}", answers.telegram_enabled),
        format!(
            "setup: tools web={} terminal={} ssh={}",
            answers.web_enabled, answers.terminal_enabled, answers.ssh_enabled
        ),
        format!("setup: webui_enabled={}", answers.webui_enabled),
    ];
    lines.extend(
        crate::cli::doctor_lines_for_path(&output)
            .map_err(|error| format!("doctor failed: {}", error.message))?,
    );
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ScriptedIo {
        answers: std::collections::VecDeque<String>,
        output: String,
    }

    impl SetupIo for ScriptedIo {
        fn write(&mut self, text: &str) -> Result<(), String> {
            self.output.push_str(text);
            Ok(())
        }

        fn read_line(&mut self, prompt: &str) -> Result<String, String> {
            self.output.push_str(prompt);
            self.answers
                .pop_front()
                .ok_or_else(|| "aborted: end of input".to_string())
        }
    }

    fn scripted(answers: &[&str]) -> ScriptedIo {
        ScriptedIo {
            answers: answers.iter().map(|s| s.to_string()).collect(),
            output: String::new(),
        }
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn openrouter_preset_defaults_to_deepseek_v41_flash() {
        assert_eq!(
            default_model_for("openrouter"),
            "deepseek/deepseek-v4.1-flash-1214"
        );
    }

    #[test]
    fn scripted_interactive_wizard_writes_valid_config_and_secret() {
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("config.toml");
        let data_dir = tmp.path().join("data");
        let data_dir_str = data_dir.display().to_string();
        let answers = [
            data_dir_str.as_str(),
            "",
            "deepseek",
            "",
            "deepseek-chat",
            "",
            "",
            "sk-secret-key",
            "n",
            "n",
            "n",
            "n",
            "n",
            "y",
        ];
        let mut io = scripted(&answers);
        let lines = run_with(&mut io, output.clone(), false, false, &no_env).unwrap();
        assert!(!io.output.contains("sk-secret-key"), "{}", io.output);
        assert!(output.is_file());
        let config = Config::load(&output).unwrap();
        assert_eq!(config.provider.kind, "openai-compatible");
        assert_eq!(config.provider.preset.as_deref(), Some("deepseek"));
        assert_eq!(
            config.provider.effective_base_url().unwrap(),
            "https://api.deepseek.com/v1"
        );
        let key_path = tmp.path().join("data/secrets/provider-key");
        assert_eq!(config.provider.key_file, key_path);
        assert_eq!(
            std::fs::read_to_string(&key_path).unwrap(),
            "sk-secret-key\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let mode = std::fs::metadata(&output).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        assert!(lines.join("\n").contains("setup: wrote"));
        assert!(lines.join("\n").contains("memory.semantic: disabled"));
        assert!(!lines.join("\n").contains("sk-secret-key"));
    }

    #[test]
    fn abort_leaves_no_file() {
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("config.toml");
        let data_dir = tmp.path().join("data");
        let data_dir_str = data_dir.display().to_string();
        let answers = [
            data_dir_str.as_str(),
            "",
            "deepseek",
            "",
            "",
            "",
            "",
            "sk-key",
            "n",
            "n",
            "n",
            "n",
            "n",
            "n",
        ];
        let mut io = scripted(&answers);
        let error = run_with(&mut io, output.clone(), false, false, &no_env).unwrap_err();
        assert!(error.contains("aborted"), "{error}");
        assert!(!output.exists());
        assert!(!tmp.path().join("data/secrets/provider-key").exists());
    }

    #[test]
    fn existing_config_requires_force() {
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("config.toml");
        std::fs::write(&output, "old").unwrap();
        let mut io = scripted(&[]);
        let error = run_with(&mut io, output.clone(), true, false, &no_env).unwrap_err();
        assert!(error.contains("--force"), "{error}");
        assert_eq!(std::fs::read_to_string(&output).unwrap(), "old");
    }

    #[test]
    fn non_interactive_uses_env_and_optional_sections() {
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("config.toml");
        let env_map: std::collections::HashMap<String, String> = [
            (
                "PICOCHILI_DATA_DIR",
                tmp.path().join("d").display().to_string(),
            ),
            (
                "PICOCHILI_WORKSPACE",
                tmp.path().join("w").display().to_string(),
            ),
            ("PICOCHILI_PRESET", "openrouter".to_string()),
            (
                "PICOCHILI_MODEL",
                "deepseek/deepseek-v4.1-flash-1214".to_string(),
            ),
            ("PICOCHILI_API_KEY", "sk-env-key".to_string()),
            ("PICOCHILI_ENABLE_WEB", "1".to_string()),
            ("PICOCHILI_ENABLE_WEBUI", "1".to_string()),
            ("PICOCHILI_WEBUI_SECRET", "web-secret".to_string()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let lookup = |key: &str| env_map.get(key).cloned();
        let mut io = scripted(&[]);
        let lines = run_with(&mut io, output.clone(), true, true, &lookup).unwrap();
        let config = Config::load(&output).unwrap();
        assert_eq!(config.provider.preset.as_deref(), Some("openrouter"));
        assert!(config.tools.web.enabled);
        // terminal defaults to enabled (matches Config::default()) unless
        // PICOCHILI_ENABLE_TERMINAL explicitly says otherwise.
        assert!(config.tools.terminal.enabled);
        assert!(config.webui.enabled);
        assert_eq!(config.webui.title, "PicoChili");
        let secret_path = config.webui.secret_file.as_ref().unwrap();
        assert_eq!(
            std::fs::read_to_string(secret_path).unwrap(),
            "web-secret\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(secret_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let joined = lines.join("\n");
        assert!(joined.contains("tools.web: enabled"), "{joined}");
        assert!(joined.contains("webui: enabled"), "{joined}");
        assert!(!joined.contains("sk-env-key"));
        assert!(!joined.contains("web-secret"));
    }

    #[test]
    fn non_interactive_supports_env_var_key_name_and_codex_preset() {
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("config.toml");
        let env_map: std::collections::HashMap<String, String> = [
            (
                "PICOCHILI_DATA_DIR",
                tmp.path().join("d").display().to_string(),
            ),
            (
                "PICOCHILI_WORKSPACE",
                tmp.path().join("w").display().to_string(),
            ),
            ("PICOCHILI_PRESET", "deepseek".to_string()),
            ("PICOCHILI_MODEL", "deepseek-chat".to_string()),
            ("PICOCHILI_KEY_ENV", "DEEPSEEK_API_KEY".to_string()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let lookup = |key: &str| env_map.get(key).cloned();
        let mut io = scripted(&[]);
        run_with(&mut io, output.clone(), true, true, &lookup).unwrap();
        let config = Config::load(&output).unwrap();
        assert_eq!(config.provider.key_env.as_deref(), Some("DEEPSEEK_API_KEY"));

        let output2 = tmp.path().join("codex.toml");
        let env_map2: std::collections::HashMap<String, String> = [
            (
                "PICOCHILI_DATA_DIR",
                tmp.path().join("d2").display().to_string(),
            ),
            (
                "PICOCHILI_WORKSPACE",
                tmp.path().join("w2").display().to_string(),
            ),
            ("PICOCHILI_PRESET", "openai-codex".to_string()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let lookup2 = |key: &str| env_map2.get(key).cloned();
        let mut io2 = scripted(&[]);
        run_with(&mut io2, output2.clone(), true, true, &lookup2).unwrap();
        let codex = Config::load(&output2).unwrap();
        assert_eq!(codex.provider.kind, "openai-codex");
        assert_eq!(codex.provider.model, DEFAULT_CODEX_MODEL);
        assert_eq!(
            codex.provider.effective_base_url().unwrap(),
            DEFAULT_CODEX_BASE_URL
        );
    }

    #[test]
    fn non_interactive_terminal_default_on_and_env_can_disable() {
        let tmp = tempfile::tempdir().unwrap();
        let base: std::collections::HashMap<String, String> = [
            (
                "PICOCHILI_DATA_DIR",
                tmp.path().join("d").display().to_string(),
            ),
            (
                "PICOCHILI_WORKSPACE",
                tmp.path().join("w").display().to_string(),
            ),
            ("PICOCHILI_PRESET", "deepseek".to_string()),
            ("PICOCHILI_MODEL", "deepseek-chat".to_string()),
            ("PICOCHILI_API_KEY", "sk-env-key".to_string()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();

        // Unset PICOCHILI_ENABLE_TERMINAL -> terminal enabled (same as Config::default()).
        let out_on = tmp.path().join("on.toml");
        let lookup_on = |key: &str| base.get(key).cloned();
        let mut io = scripted(&[]);
        run_with(&mut io, out_on.clone(), true, true, &lookup_on).unwrap();
        let on_cfg = Config::load(&out_on).unwrap();
        assert!(on_cfg.tools.terminal.enabled, "terminal should default on");
        assert!(on_cfg.tools.terminal.shell);

        // Explicit PICOCHILI_ENABLE_TERMINAL=0 -> disabled.
        let mut off = base.clone();
        off.insert("PICOCHILI_ENABLE_TERMINAL".to_string(), "0".to_string());
        let out_off = tmp.path().join("off.toml");
        let lookup_off = |key: &str| off.get(key).cloned();
        let mut io2 = scripted(&[]);
        run_with(&mut io2, out_off.clone(), true, true, &lookup_off).unwrap();
        let off_cfg = Config::load(&out_off).unwrap();
        assert!(!off_cfg.tools.terminal.enabled);
        assert!(!off_cfg.tools.terminal.shell);
    }
}
