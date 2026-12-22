//! `voice transcribe FILE` / `voice speak TEXT --out FILE` CLI support.
//!
//! Speech output is written atomically-ish with 0600 permissions and never
//! overwrites an existing file unless `--force` is passed.

use pico_wire::voice::{VoiceClient, VoiceConfig as WireVoiceConfig, MAX_AUDIO_INPUT_BYTES};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

use crate::cli::CliError;
use crate::config::Config;
use crate::exit::ExitCode;
use crate::paths::read_secret_file;

fn voice_error(message: impl Into<String>) -> CliError {
    CliError::new(ExitCode::Upstream, "voice", message)
}

fn usage_error(message: impl Into<String>) -> CliError {
    CliError::usage("usage", message)
}

fn wire_voice_config(voice: &crate::config::VoiceConfig) -> WireVoiceConfig {
    WireVoiceConfig {
        base_url: voice.base_url.trim().to_string(),
        stt_model: voice.stt_model.trim().to_string(),
        tts_model: voice.tts_model.trim().to_string(),
        voice: voice.voice.trim().to_string(),
        timeout_secs: voice.timeout_secs,
        ca_file: voice
            .ca_file
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
    }
}

fn build_client(config: &Config) -> Result<VoiceClient, CliError> {
    let voice = &config.voice;
    let key_file = voice
        .key_file
        .as_ref()
        .ok_or_else(|| usage_error("voice.key_file is not configured"))?;
    let key = read_secret_file(key_file)
        .map_err(|e| usage_error(format!("voice.key_file: {e}")))?
        .ok_or_else(|| usage_error("voice.key_file is missing or empty"))?;
    Ok(VoiceClient::new(wire_voice_config(voice), key))
}

fn blocking_runtime() -> Result<tokio::runtime::Runtime, CliError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| CliError::new(ExitCode::StorageRecovery, "runtime", e.to_string()))
}

fn mime_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("wav") => "audio/wav",
        Some("mp3") => "audio/mpeg",
        Some("m4a") => "audio/mp4",
        Some("ogg") | Some("oga") => "audio/ogg",
        Some("flac") => "audio/flac",
        Some("webm") => "audio/webm",
        Some("aac") => "audio/aac",
        Some("mp4") => "audio/mp4",
        _ => "application/octet-stream",
    }
}

fn filename_for_path(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "audio.bin".to_string())
}

/// Transcribe `file` and return the transcript text.
pub fn transcribe(config: &Config, file: &Path) -> Result<String, CliError> {
    if file.as_os_str().is_empty() {
        return Err(usage_error("audio file path must not be empty"));
    }
    let metadata = std::fs::metadata(file)
        .map_err(|e| usage_error(format!("cannot read {}: {e}", file.display())))?;
    if !metadata.is_file() {
        return Err(usage_error(format!(
            "{} is not a regular file",
            file.display()
        )));
    }
    if metadata.len() > MAX_AUDIO_INPUT_BYTES as u64 {
        return Err(CliError::new(
            ExitCode::ResourceLimit,
            "resource_limit",
            format!(
                "audio file is {} bytes, limit is {MAX_AUDIO_INPUT_BYTES}",
                metadata.len()
            ),
        ));
    }
    let audio = std::fs::read(file)
        .map_err(|e| usage_error(format!("cannot read {}: {e}", file.display())))?;
    let client = build_client(config)?;
    let runtime = blocking_runtime()?;
    let filename = filename_for_path(file);
    let mime = mime_for_path(file);
    runtime
        .block_on(client.transcribe(&audio, &filename, mime))
        .map_err(|e| voice_error(format!("transcription failed: {e}")))
}

/// Write speech output bytes to `path`, 0600, refusing overwrite without
/// `force`.
pub fn write_audio_file(path: &Path, bytes: &[u8], force: bool) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("output file path must not be empty".to_string());
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
    }
    let mut options = OpenOptions::new();
    options.write(true);
    if force {
        options.create(true).truncate(true);
    } else {
        options.create_new(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::AlreadyExists && !force {
            format!(
                "refusing to overwrite existing file {} (pass --force to overwrite)",
                path.display()
            )
        } else {
            format!("cannot create {}: {err}", path.display())
        }
    })?;
    file.write_all(bytes)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    file.flush()
        .map_err(|e| format!("cannot flush {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("cannot set permissions on {}: {e}", path.display()))?;
    }
    Ok(())
}

/// Synthesize `text` and write the audio bytes to `out`.
pub fn speak(
    config: &Config,
    text: &str,
    out: &Path,
    force: bool,
) -> Result<Vec<String>, CliError> {
    if text.is_empty() {
        return Err(usage_error("speech text must not be empty"));
    }
    if out.as_os_str().is_empty() {
        return Err(usage_error("--out path must not be empty"));
    }
    if !force && out.exists() {
        return Err(usage_error(format!(
            "refusing to overwrite existing file {} (pass --force to overwrite)",
            out.display()
        )));
    }
    let client = build_client(config)?;
    let runtime = blocking_runtime()?;
    let audio = runtime
        .block_on(client.speak(text))
        .map_err(|e| voice_error(format!("speech synthesis failed: {e}")))?;
    write_audio_file(out, &audio, force).map_err(|message| {
        if message.contains("refusing to overwrite") {
            usage_error(message)
        } else {
            CliError::new(ExitCode::StorageRecovery, "storage", message)
        }
    })?;
    Ok(vec![format!(
        "wrote {} bytes to {}",
        audio.len(),
        out.display()
    )])
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn write_audio_file_sets_0600_and_refuses_overwrite() {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("speech.mp3");
        write_audio_file(&out, b"first", false).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"first");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let err = write_audio_file(&out, b"second", false).unwrap_err();
        assert!(err.contains("refusing to overwrite"), "{err}");
        assert_eq!(std::fs::read(&out).unwrap(), b"first");

        write_audio_file(&out, b"second", true).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"second");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn mime_detection_and_empty_paths() {
        assert_eq!(mime_for_path(Path::new("a.wav")), "audio/wav");
        assert_eq!(mime_for_path(Path::new("a.MP3")), "audio/mpeg");
        assert_eq!(
            mime_for_path(Path::new("a.bin")),
            "application/octet-stream"
        );
        assert_eq!(filename_for_path(Path::new("/tmp/x.wav")), "x.wav");
        assert!(write_audio_file(Path::new(""), b"x", false).is_err());
    }

    #[test]
    fn voice_ca_file_is_passed_through_to_wire_config() {
        let tmp = TempDir::new().unwrap();
        let config_text = format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "m"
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
[voice]
base_url = "https://voice.internalhost.net/v1"
stt_model = "whisper-1"
tts_model = "tts-1"
voice = "alloy"
ca_file = "/etc/picohermes/voice-ca.pem"
"#,
            tmp.path().join("data").display(),
            tmp.path().join("work").display()
        );
        let config = Config::parse_str(&config_text).unwrap();
        let wire = wire_voice_config(&config.voice);
        assert_eq!(
            wire.ca_file.as_deref(),
            Some("/etc/picohermes/voice-ca.pem")
        );
        assert_eq!(wire.base_url, "https://voice.internalhost.net/v1");

        let mut without_ca = config.clone();
        without_ca.voice.ca_file = None;
        assert!(wire_voice_config(&without_ca.voice).ca_file.is_none());
    }

    #[test]
    fn speak_refuses_existing_file_before_network() {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("exists.mp3");
        std::fs::write(&out, b"keep").unwrap();
        let config_text = format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"
[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "m"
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
        );
        let config = Config::parse_str(&config_text).unwrap();
        let err = speak(&config, "hello", &out, false).unwrap_err();
        assert_eq!(err.kind, "usage");
        assert!(err.message.contains("refusing to overwrite"));
        assert_eq!(std::fs::read(&out).unwrap(), b"keep");
    }
}
