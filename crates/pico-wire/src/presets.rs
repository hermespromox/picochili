//! Base URL presets for well-known OpenAI-compatible providers.

/// Return the OpenAI-compatible API base URL for a preset name.
///
/// Names are matched case-insensitively after trimming whitespace. Unknown
/// names return `None`.
pub fn openai_compatible_preset(name: &str) -> Option<&'static str> {
    let key = name.trim().to_ascii_lowercase();
    match key.as_str() {
        "openrouter" => Some("https://openrouter.ai/api/v1"),
        "deepseek" => Some("https://api.deepseek.com/v1"),
        "xai" => Some("https://api.x.ai/v1"),
        "groq" => Some("https://api.groq.com/openai/v1"),
        "mistral" => Some("https://api.mistral.ai/v1"),
        "together" => Some("https://api.together.xyz/v1"),
        "ollama" => Some("http://127.0.0.1:11434/v1"),
        "lmstudio" => Some("http://127.0.0.1:1234/v1"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_presets_resolve() {
        let expected = [
            ("openrouter", "https://openrouter.ai/api/v1"),
            ("deepseek", "https://api.deepseek.com/v1"),
            ("xai", "https://api.x.ai/v1"),
            ("groq", "https://api.groq.com/openai/v1"),
            ("mistral", "https://api.mistral.ai/v1"),
            ("together", "https://api.together.xyz/v1"),
            ("ollama", "http://127.0.0.1:11434/v1"),
            ("lmstudio", "http://127.0.0.1:1234/v1"),
        ];
        for (name, url) in expected {
            assert_eq!(openai_compatible_preset(name), Some(url), "{name}");
        }
    }

    #[test]
    fn preset_names_are_normalized() {
        assert_eq!(
            openai_compatible_preset("  OpenRouter "),
            Some("https://openrouter.ai/api/v1")
        );
        assert_eq!(
            openai_compatible_preset("DeepSeek"),
            Some("https://api.deepseek.com/v1")
        );
    }

    #[test]
    fn unknown_preset_returns_none() {
        assert_eq!(openai_compatible_preset(""), None);
        assert_eq!(openai_compatible_preset("nope"), None);
    }
}
