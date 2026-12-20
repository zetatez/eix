//! Built-in hints about provider models.
//!
//! Provider catalogs are useful but uneven: OpenRouter reports prices and
//! windows, OpenAI reports neither, and Gemini reports only the window. This
//! module supplies the missing numbers for well-known families so `/model` can
//! show a window and a cost before the first request, and so context budgeting
//! does not fall back to the conservative 32k default for a 200k model.
//!
//! Every value is a hint: an explicit `[[models]]` entry or a value reported by
//! the provider's own catalog always wins. Prices are public list prices in USD
//! per million tokens; treat them as an estimate, not an invoice.

/// Context window and list price for one model family.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelMetadata {
    /// Prefix matched case-insensitively against the API model id.
    pub prefix: &'static str,
    /// Advertised context window in tokens.
    pub context_tokens: usize,
    /// USD per million input tokens.
    pub input_cost: f64,
    /// USD per million output tokens.
    pub output_cost: f64,
}

/// Families whose published window and price are stable enough to hard-code.
///
/// Matching is longest-prefix, so `claude-opus-4` wins over `claude`. A model
/// that is not listed simply keeps whatever the provider reported.
const KNOWN: &[ModelMetadata] = &[
    // OpenAI.
    metadata("gpt-5", 400_000, 1.25, 10.0),
    metadata("gpt-4.1-mini", 1_047_576, 0.40, 1.60),
    metadata("gpt-4.1-nano", 1_047_576, 0.10, 0.40),
    metadata("gpt-4.1", 1_047_576, 2.00, 8.00),
    metadata("gpt-4o-mini", 128_000, 0.15, 0.60),
    metadata("gpt-4o", 128_000, 2.50, 10.00),
    metadata("gpt-4-turbo", 128_000, 10.00, 30.00),
    metadata("o4-mini", 200_000, 1.10, 4.40),
    metadata("o3-mini", 200_000, 1.10, 4.40),
    metadata("o3", 200_000, 2.00, 8.00),
    metadata("o1-mini", 128_000, 3.00, 12.00),
    metadata("o1", 200_000, 15.00, 60.00),
    // Anthropic. The 4.x generation supports 1M with a beta header, but the
    // default window is what a request may assume.
    metadata("claude-opus-4", 200_000, 15.00, 75.00),
    metadata("claude-sonnet-4", 200_000, 3.00, 15.00),
    metadata("claude-haiku-4", 200_000, 1.00, 5.00),
    metadata("claude-3-7-sonnet", 200_000, 3.00, 15.00),
    metadata("claude-3-5-sonnet", 200_000, 3.00, 15.00),
    metadata("claude-3-5-haiku", 200_000, 0.80, 4.00),
    metadata("claude-3-opus", 200_000, 15.00, 75.00),
    // Google.
    metadata("gemini-2.5-pro", 1_048_576, 1.25, 10.00),
    metadata("gemini-2.5-flash", 1_048_576, 0.30, 2.50),
    metadata("gemini-2.0-flash", 1_048_576, 0.10, 0.40),
    // DeepSeek.
    metadata("deepseek-chat", 128_000, 0.27, 1.10),
    metadata("deepseek-reasoner", 128_000, 0.55, 2.19),
    metadata("deepseek-v3", 128_000, 0.27, 1.10),
    metadata("deepseek-v4", 128_000, 0.27, 1.10),
    metadata("deepseek-r1", 128_000, 0.55, 2.19),
    // Meta / Mistral / Qwen families served by OpenAI-compatible hosts.
    metadata("llama-3.3-70b", 128_000, 0.59, 0.79),
    metadata("llama-3.1-405b", 128_000, 3.00, 3.00),
    metadata("llama-3.1-70b", 128_000, 0.59, 0.79),
    metadata("mistral-large", 128_000, 2.00, 6.00),
    metadata("qwen3-coder", 262_144, 0.30, 1.20),
    metadata("qwen-max", 32_768, 1.60, 6.40),
    // Local models served by Ollama/vLLM: the window is the model's own, and
    // there is nothing to bill, so a zero price is correct rather than unknown.
    metadata("qwen2.5-coder", 32_768, 0.0, 0.0),
    metadata("kimi-k2", 262_144, 0.60, 2.50),
    metadata("glm-4.6", 200_000, 0.60, 2.20),
    metadata("grok-4", 256_000, 3.00, 15.00),
    metadata("grok-3", 131_072, 3.00, 15.00),
];

const fn metadata(
    prefix: &'static str,
    context_tokens: usize,
    input_cost: f64,
    output_cost: f64,
) -> ModelMetadata {
    ModelMetadata {
        prefix,
        context_tokens,
        input_cost,
        output_cost,
    }
}

/// Built-in hints for `api_model`, or `None` when the family is unknown.
///
/// Aggregators prefix the vendor (`anthropic/claude-sonnet-4`), so the part
/// after the last `/` is matched too. The caller keeps any value the provider
/// reported; this only fills gaps.
pub fn metadata_for(api_model: &str) -> Option<ModelMetadata> {
    let id = api_model.trim().to_ascii_lowercase();
    let leaf = id.rsplit('/').next().unwrap_or(&id);
    let found = [id.as_str(), leaf].into_iter().find_map(|candidate| {
        KNOWN
            .iter()
            .filter(|entry| candidate.starts_with(entry.prefix))
            .max_by_key(|entry| entry.prefix.len())
            .copied()
    });
    found
}

/// Fragments that mark a catalog entry as something other than a chat model.
/// Embedding, speech, image and moderation endpoints are frequently listed by
/// OpenAI-compatible catalogs and are useless in `/model`.
const NON_CHAT: &[&str] = &[
    "embed",
    "whisper",
    "transcribe",
    "-tts",
    "tts-",
    "dall-e",
    "dalle",
    "moderation",
    "rerank",
    "bge-",
    "clip-vit",
    "stable-diffusion",
    "sdxl",
    "llama-guard",
    "text-similarity",
];

/// Whether a catalog id looks like a chat/completion model.
///
/// Unknown ids are kept: a provider may serve a chat model under a name this
/// list has never seen, and hiding it would be worse than showing one extra
/// row. Explicit `include_models` patterns override this.
pub fn looks_like_chat_model(api_model: &str) -> bool {
    let id = api_model.trim().to_ascii_lowercase();
    !NON_CHAT.iter().any(|fragment| id.contains(fragment))
}

/// Case-insensitive pattern match used by `include_models` / `exclude_models`.
///
/// A pattern without `*` matches as a substring, which is what most people
/// mean by "filter out embeddings". `*` matches any run of characters, so
/// `gemini-2*` works when a plain substring is too broad.
pub fn pattern_matches(pattern: &str, api_model: &str) -> bool {
    let pattern = pattern.trim().to_ascii_lowercase();
    let id = api_model.trim().to_ascii_lowercase();
    if pattern.is_empty() {
        return false;
    }
    let Some((first, rest)) = pattern.split_once('*') else {
        return id.contains(&pattern);
    };
    let Some((middle, last)) = rest.rsplit_once('*') else {
        return id.starts_with(first) && id.ends_with(rest) && id.len() >= first.len() + rest.len();
    };
    id.starts_with(first) && id.ends_with(last) && id.contains(middle)
}

/// One provider whose endpoint and defaults are known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderPreset {
    /// Config table key and model-id prefix.
    pub key: &'static str,
    /// Display name.
    pub name: &'static str,
    /// API root.
    pub base_url: &'static str,
    /// Wire protocol name, as accepted by `kind` in the config.
    pub kind: &'static str,
    /// Suggested default model.
    pub model: &'static str,
    /// Environment variable commonly holding the key.
    pub api_key_env: &'static str,
}

const PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        key: "openai",
        name: "OpenAI",
        base_url: "https://api.openai.com/v1",
        kind: "openai",
        model: "gpt-5",
        api_key_env: "OPENAI_API_KEY",
    },
    ProviderPreset {
        key: "anthropic",
        name: "Anthropic",
        base_url: "https://api.anthropic.com",
        kind: "anthropic",
        model: "claude-sonnet-4",
        api_key_env: "ANTHROPIC_API_KEY",
    },
    ProviderPreset {
        key: "gemini",
        name: "Google Gemini",
        base_url: "https://generativelanguage.googleapis.com/v1beta",
        kind: "gemini",
        model: "gemini-2.5-pro",
        api_key_env: "GEMINI_API_KEY",
    },
    ProviderPreset {
        key: "deepseek",
        name: "DeepSeek",
        base_url: "https://api.deepseek.com",
        kind: "openai",
        model: "deepseek-chat",
        api_key_env: "DEEPSEEK_API_KEY",
    },
    ProviderPreset {
        key: "deepseek-native",
        name: "DeepSeek (native Messages)",
        base_url: "https://api.deepseek.com/anthropic",
        kind: "deepseek",
        model: "deepseek-v4-flash",
        api_key_env: "DEEPSEEK_API_KEY",
    },
    ProviderPreset {
        key: "openrouter",
        name: "OpenRouter",
        base_url: "https://openrouter.ai/api/v1",
        kind: "openai",
        model: "anthropic/claude-sonnet-4",
        api_key_env: "OPENROUTER_API_KEY",
    },
    ProviderPreset {
        key: "groq",
        name: "Groq",
        base_url: "https://api.groq.com/openai/v1",
        kind: "openai",
        model: "llama-3.3-70b-versatile",
        api_key_env: "GROQ_API_KEY",
    },
    ProviderPreset {
        key: "xai",
        name: "xAI",
        base_url: "https://api.x.ai/v1",
        kind: "openai",
        model: "grok-3",
        api_key_env: "XAI_API_KEY",
    },
    ProviderPreset {
        key: "mistral",
        name: "Mistral",
        base_url: "https://api.mistral.ai/v1",
        kind: "openai",
        model: "mistral-large-latest",
        api_key_env: "MISTRAL_API_KEY",
    },
    ProviderPreset {
        key: "moonshot",
        name: "Moonshot (Kimi)",
        base_url: "https://api.moonshot.cn/v1",
        kind: "openai",
        model: "kimi-k2-0905-preview",
        api_key_env: "MOONSHOT_API_KEY",
    },
    ProviderPreset {
        key: "zhipu",
        name: "Zhipu (GLM)",
        base_url: "https://open.bigmodel.cn/api/paas/v4",
        kind: "openai",
        model: "glm-4.6",
        api_key_env: "ZHIPU_API_KEY",
    },
    ProviderPreset {
        key: "dashscope",
        name: "Alibaba DashScope (Qwen)",
        base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        kind: "openai",
        model: "qwen-max",
        api_key_env: "DASHSCOPE_API_KEY",
    },
    ProviderPreset {
        key: "together",
        name: "Together AI",
        base_url: "https://api.together.xyz/v1",
        kind: "openai",
        model: "meta-llama/Llama-3.3-70B-Instruct-Turbo",
        api_key_env: "TOGETHER_API_KEY",
    },
    ProviderPreset {
        key: "cerebras",
        name: "Cerebras",
        base_url: "https://api.cerebras.ai/v1",
        kind: "openai",
        model: "llama-3.3-70b",
        api_key_env: "CEREBRAS_API_KEY",
    },
    ProviderPreset {
        key: "ollama",
        name: "Ollama (local)",
        base_url: "http://localhost:11434/v1",
        kind: "openai",
        model: "qwen2.5-coder:7b",
        api_key_env: "",
    },
];

/// Every built-in provider preset.
pub fn presets() -> &'static [ProviderPreset] {
    PRESETS
}

/// Look up a preset by key, display name or a common alias.
pub fn preset(name: &str) -> Option<&'static ProviderPreset> {
    let name = name.trim();
    PRESETS
        .iter()
        .find(|preset| preset.key.eq_ignore_ascii_case(name))
        .or_else(|| {
            PRESETS
                .iter()
                .find(|preset| preset.name.eq_ignore_ascii_case(name))
        })
        .or_else(|| match name.to_ascii_lowercase().as_str() {
            "claude" => preset("anthropic"),
            "google" => preset("gemini"),
            "kimi" => preset("moonshot"),
            "glm" | "bigmodel" => preset("zhipu"),
            "qwen" | "aliyun" => preset("dashscope"),
            "together-ai" => preset("together"),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn longest_prefix_wins() {
        let mini = metadata_for("gpt-4o-mini").expect("known");
        assert_eq!(mini.context_tokens, 128_000);
        assert!((mini.input_cost - 0.15).abs() < 1e-9);

        let sonnet = metadata_for("claude-sonnet-4-20250514").expect("known");
        assert_eq!(sonnet.context_tokens, 200_000);
        assert!((sonnet.output_cost - 15.0).abs() < 1e-9);

        // Case and aggregator prefixes do not matter: the vendor part before
        // the last `/` is ignored when the whole id is unknown.
        assert_eq!(
            metadata_for("OpenAI/GPT-5").map(|meta| meta.context_tokens),
            Some(400_000)
        );
        assert_eq!(
            metadata_for("anthropic/claude-sonnet-4").map(|meta| meta.input_cost),
            Some(3.0)
        );
        assert!(metadata_for("GPT-5").is_some());
        assert!(metadata_for("some-new-model").is_none());
    }

    #[test]
    fn non_chat_entries_are_filtered() {
        for id in [
            "text-embedding-3-large",
            "whisper-1",
            "tts-1-hd",
            "dall-e-3",
            "omni-moderation-latest",
            "llama-guard-3-8b",
        ] {
            assert!(!looks_like_chat_model(id), "{id} should be filtered");
        }
        for id in [
            "gpt-5",
            "claude-sonnet-4",
            "llama-3.3-70b-versatile",
            "qwen3-coder",
        ] {
            assert!(looks_like_chat_model(id), "{id} should be kept");
        }
    }

    #[test]
    fn presets_resolve_aliases() {
        assert_eq!(preset("claude").map(|p| p.key), Some("anthropic"));
        assert_eq!(preset("kimi").map(|p| p.key), Some("moonshot"));
        assert_eq!(preset("OpenAI").map(|p| p.key), Some("openai"));
        assert_eq!(preset("Google Gemini").map(|p| p.key), Some("gemini"));
        assert!(preset("nope").is_none());
        // Every default model in a preset resolves to a known family so new
        // installations show a window instead of the 32k fallback.
        for preset in presets() {
            assert!(
                metadata_for(preset.model).is_some(),
                "{} has no metadata for {}",
                preset.key,
                preset.model
            );
        }
    }
}
