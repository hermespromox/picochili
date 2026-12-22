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
        "actual" => Some("https://api.actual.inc/v1"),
        "ai-gateway" => Some("https://ai-gateway.vercel.sh/v1"),
        "alibaba" => Some("https://dashscope-intl.aliyuncs.com/compatible-mode/v1"),
        "alibaba-coding-plan" => Some("https://coding-intl.dashscope.aliyuncs.com/v1"),
        "arcee" => Some("https://api.arcee.ai/api/v1"),
        "commandcode" => Some("https://api.commandcode.ai/provider/v1"),
        "deepinfra" => Some("https://api.deepinfra.com/v1/openai"),
        "fireworks" => Some("https://api.fireworks.ai/inference/v1"),
        "gmi" => Some("https://api.gmi-serving.com/v1"),
        "huggingface" => Some("https://router.huggingface.co/v1"),
        "kilocode" => Some("https://api.kilo.ai/api/gateway"),
        "kimi-coding" => Some("https://api.moonshot.ai/v1"),
        "meta-ai" => Some("https://api.meta.ai/v1"),
        "minimax" => Some("https://api.minimax.io/v1"),
        "nebius-token-factory" => Some("https://api.tokenfactory.nebius.com/v1"),
        "nous" => Some("https://inference-api.nousresearch.com/v1"),
        "novita" => Some("https://api.novita.ai/openai/v1"),
        "nvidia" => Some("https://integrate.api.nvidia.com/v1"),
        "ollama-cloud" => Some("https://ollama.com/v1"),
        "opencode-zen" => Some("https://opencode.ai/zen/v1"),
        "router" => Some("https://api.router.com/v1"),
        "stepfun" => Some("https://api.stepfun.ai/step_plan/v1"),
        "upstage" => Some("https://api.upstage.ai/v1"),
        "xiaomi" => Some("https://api.xiaomimimo.com/v1"),
        "zai" => Some("https://api.z.ai/api/paas/v4"),
        "qwen-oauth" => Some("https://portal.qwen.ai/v1"),
        _ => None,
    }
}

/// Return a short reason why a provider cannot be used through a simple
/// OpenAI-compatible base URL + Bearer key preset.
///
/// These providers require native request signing or a custom authentication
/// flow, so callers must use a dedicated transport instead of a preset.
pub fn preset_requires_native_auth(name: &str) -> Option<&'static str> {
    let key = name.trim().to_ascii_lowercase();
    match key.as_str() {
        "anthropic" => {
            Some("Anthropic API requires the native Messages protocol and x-api-key auth")
        }
        "azure-foundry" => Some(
            "Azure AI Foundry requires per-deployment endpoints and Azure API-key/auth headers",
        ),
        "bedrock" => Some("Amazon Bedrock requires AWS SigV4 request signing"),
        "vertex" => Some("Google Vertex AI requires OAuth2 service-account access tokens"),
        // `openai-codex` is intentionally absent: it is supported natively by
        // the authorization-code + PKCE flow in [`crate::oauth`]
        // (`auth_code_presets()`), so it is no longer "native auth missing".
        // It also remains absent from `openai_compatible_preset`.
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXPECTED: [(&str, &str); 34] = [
        ("openrouter", "https://openrouter.ai/api/v1"),
        ("deepseek", "https://api.deepseek.com/v1"),
        ("xai", "https://api.x.ai/v1"),
        ("groq", "https://api.groq.com/openai/v1"),
        ("mistral", "https://api.mistral.ai/v1"),
        ("together", "https://api.together.xyz/v1"),
        ("ollama", "http://127.0.0.1:11434/v1"),
        ("lmstudio", "http://127.0.0.1:1234/v1"),
        ("actual", "https://api.actual.inc/v1"),
        ("ai-gateway", "https://ai-gateway.vercel.sh/v1"),
        (
            "alibaba",
            "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        ),
        (
            "alibaba-coding-plan",
            "https://coding-intl.dashscope.aliyuncs.com/v1",
        ),
        ("arcee", "https://api.arcee.ai/api/v1"),
        ("commandcode", "https://api.commandcode.ai/provider/v1"),
        ("deepinfra", "https://api.deepinfra.com/v1/openai"),
        ("fireworks", "https://api.fireworks.ai/inference/v1"),
        ("gmi", "https://api.gmi-serving.com/v1"),
        ("huggingface", "https://router.huggingface.co/v1"),
        ("kilocode", "https://api.kilo.ai/api/gateway"),
        ("kimi-coding", "https://api.moonshot.ai/v1"),
        ("meta-ai", "https://api.meta.ai/v1"),
        ("minimax", "https://api.minimax.io/v1"),
        (
            "nebius-token-factory",
            "https://api.tokenfactory.nebius.com/v1",
        ),
        ("nous", "https://inference-api.nousresearch.com/v1"),
        ("novita", "https://api.novita.ai/openai/v1"),
        ("nvidia", "https://integrate.api.nvidia.com/v1"),
        ("ollama-cloud", "https://ollama.com/v1"),
        ("opencode-zen", "https://opencode.ai/zen/v1"),
        ("router", "https://api.router.com/v1"),
        ("stepfun", "https://api.stepfun.ai/step_plan/v1"),
        ("upstage", "https://api.upstage.ai/v1"),
        ("xiaomi", "https://api.xiaomimimo.com/v1"),
        ("zai", "https://api.z.ai/api/paas/v4"),
        ("qwen-oauth", "https://portal.qwen.ai/v1"),
    ];

    const NATIVE_AUTH: [&str; 4] = ["anthropic", "azure-foundry", "bedrock", "vertex"];

    #[test]
    fn known_presets_resolve() {
        for (name, url) in EXPECTED {
            assert_eq!(openai_compatible_preset(name), Some(url), "{name}");
        }
    }

    #[test]
    fn preset_names_are_normalized() {
        for (name, url) in EXPECTED {
            let upper = name.to_ascii_uppercase();
            assert_eq!(openai_compatible_preset(&upper), Some(url), "{upper}");
            let padded = format!(" \t{name} \n");
            assert_eq!(openai_compatible_preset(&padded), Some(url), "{name}");
        }
    }

    #[test]
    fn unknown_preset_returns_none() {
        assert_eq!(openai_compatible_preset(""), None);
        assert_eq!(openai_compatible_preset("nope"), None);
        assert_eq!(openai_compatible_preset("  nope  "), None);
        assert_eq!(openai_compatible_preset("openai"), None);
    }

    #[test]
    fn native_auth_providers_are_not_presets() {
        for name in NATIVE_AUTH {
            assert_eq!(openai_compatible_preset(name), None, "{name}");
            let reason = preset_requires_native_auth(name);
            assert!(reason.is_some(), "{name}");
            assert!(!reason.unwrap_or_default().trim().is_empty(), "{name}");
        }
    }

    #[test]
    fn native_auth_lookup_is_normalized() {
        for name in NATIVE_AUTH {
            let upper = name.to_ascii_uppercase();
            let padded = format!("  {upper}  ");
            assert_eq!(
                preset_requires_native_auth(&padded),
                preset_requires_native_auth(name),
                "{name}"
            );
            assert!(preset_requires_native_auth(&upper).is_some(), "{upper}");
        }
    }

    #[test]
    fn native_auth_unknown_returns_none() {
        assert_eq!(preset_requires_native_auth(""), None);
        assert_eq!(preset_requires_native_auth("nope"), None);
        assert_eq!(preset_requires_native_auth("openrouter"), None);
    }

    #[test]
    fn openai_codex_is_supported_by_the_pkce_auth_code_flow() {
        // Still not a simple OpenAI-compatible preset, but no longer reported
        // as missing native auth: pico-wire::oauth::auth_code_presets()
        // provides the openai-codex AuthCodeFlow.
        assert_eq!(openai_compatible_preset("openai-codex"), None);
        assert_eq!(preset_requires_native_auth("openai-codex"), None);
        assert_eq!(preset_requires_native_auth("  OpenAI-Codex "), None);
    }

    #[test]
    fn preset_and_native_auth_sets_do_not_overlap() {
        for (name, _) in EXPECTED {
            assert_eq!(preset_requires_native_auth(name), None, "{name}");
        }
    }
}
