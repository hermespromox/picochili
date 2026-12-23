//! Per-session Telegram `/voice on|off|auto` preference persistence.
//!
//! Stored as a small bounded JSON map (0600) under the data directory, capped at
//! 64 sessions. Missing/corrupt files fall back to `auto` (the previous
//! behavior: reply with voice only to voice notes when `voice_replies` is on).

use std::collections::BTreeMap;
use std::path::PathBuf;

/// Maximum sessions tracked in the preference map.
pub const MAX_VOICE_PREF_SESSIONS: usize = 64;
/// Maximum preference file size read from disk.
pub const MAX_VOICE_PREF_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VoiceMode {
    On,
    Off,
    #[default]
    Auto,
}

impl VoiceMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "on" => Some(VoiceMode::On),
            "off" => Some(VoiceMode::Off),
            "auto" => Some(VoiceMode::Auto),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            VoiceMode::On => "on",
            VoiceMode::Off => "off",
            VoiceMode::Auto => "auto",
        }
    }

    /// Voice replies enabled for a text-originated turn?
    pub fn voice_for_text(self, configured: bool) -> bool {
        matches!(self, VoiceMode::On) && configured
    }

    /// Voice replies enabled for an inbound voice note?
    pub fn voice_for_voice(self, configured: bool, config_voice_replies: bool) -> bool {
        match self {
            VoiceMode::On => configured,
            VoiceMode::Off => false,
            VoiceMode::Auto => configured && config_voice_replies,
        }
    }
}

#[derive(Debug, Clone)]
pub struct VoicePrefs {
    path: PathBuf,
    modes: BTreeMap<String, VoiceMode>,
}

impl VoicePrefs {
    /// Load preferences from `path`, ignoring missing/corrupt files safely.
    pub fn open(path: PathBuf) -> Self {
        let mut modes = BTreeMap::new();
        if let Ok(meta) = std::fs::metadata(&path) {
            if meta.len() <= MAX_VOICE_PREF_BYTES {
                if let Ok(bytes) = std::fs::read(&path) {
                    if let Ok(parsed) = serde_json::from_slice::<BTreeMap<String, String>>(&bytes) {
                        for (session, mode) in parsed.into_iter().take(MAX_VOICE_PREF_SESSIONS) {
                            if let Some(mode) = VoiceMode::parse(&mode) {
                                modes.insert(session, mode);
                            }
                        }
                    }
                }
            }
        }
        Self { path, modes }
    }

    pub fn get(&self, session: &str) -> VoiceMode {
        self.modes.get(session).copied().unwrap_or_default()
    }

    /// Persist `mode` for `session`. Returns an error when the map is full and
    /// the session is new, or when the file cannot be written.
    pub fn set(&mut self, session: &str, mode: VoiceMode) -> Result<(), String> {
        if !self.modes.contains_key(session) && self.modes.len() >= MAX_VOICE_PREF_SESSIONS {
            return Err("voice preference map is full".to_string());
        }
        let previous = self.modes.insert(session.to_string(), mode);
        if let Err(err) = self.save() {
            match previous {
                Some(prev) => {
                    self.modes.insert(session.to_string(), prev);
                }
                None => {
                    self.modes.remove(session);
                }
            }
            return Err(err);
        }
        Ok(())
    }

    fn save(&self) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let raw: BTreeMap<String, &str> = self
            .modes
            .iter()
            .map(|(session, mode)| (session.clone(), mode.as_str()))
            .collect();
        let bytes = serde_json::to_vec(&raw).map_err(|e| e.to_string())?;
        pico_store::fsutil::atomic_write(&self.path, &bytes).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_modes_and_applies_auto_semantics() {
        assert_eq!(VoiceMode::parse("ON"), Some(VoiceMode::On));
        assert_eq!(VoiceMode::parse("off"), Some(VoiceMode::Off));
        assert_eq!(VoiceMode::parse("auto"), Some(VoiceMode::Auto));
        assert_eq!(VoiceMode::parse("loud"), None);
        assert!(!VoiceMode::Auto.voice_for_text(true));
        assert!(VoiceMode::On.voice_for_text(true));
        assert!(!VoiceMode::On.voice_for_text(false));
        assert!(VoiceMode::Auto.voice_for_voice(true, true));
        assert!(!VoiceMode::Auto.voice_for_voice(true, false));
        assert!(!VoiceMode::Off.voice_for_voice(true, true));
        assert!(VoiceMode::On.voice_for_voice(true, false));
    }

    #[test]
    fn persists_per_session_mode_with_0600_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data").join("telegram-voice-prefs.json");
        let mut prefs = VoicePrefs::open(path.clone());
        assert_eq!(prefs.get("telegram"), VoiceMode::Auto);
        prefs.set("telegram", VoiceMode::On).unwrap();
        prefs.set("other", VoiceMode::Off).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let reloaded = VoicePrefs::open(path);
        assert_eq!(reloaded.get("telegram"), VoiceMode::On);
        assert_eq!(reloaded.get("other"), VoiceMode::Off);
        assert_eq!(reloaded.get("unknown"), VoiceMode::Auto);
    }

    #[test]
    fn corrupt_file_falls_back_to_auto() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prefs.json");
        std::fs::write(&path, b"not json").unwrap();
        let prefs = VoicePrefs::open(path);
        assert_eq!(prefs.get("telegram"), VoiceMode::Auto);
    }
}
