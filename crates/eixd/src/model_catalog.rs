//! Fetch each provider's model catalog for `/model`.
//!
//! Every configured provider is queried concurrently. A provider that is
//! offline, rejects the credential or does not implement `GET /models` only
//! contributes a warning; the statically configured default provider and the
//! `[[models]]` entries always remain selectable.
//!
//! The wire protocol decides three things: where the catalog lives
//! ([`ProviderKind::models_endpoint`]), how the credential travels, and how a
//! row is read. Gemini and Anthropic paginate; OpenAI-compatible servers
//! generally return the whole list, so pagination stops after one page there.

use std::time::Duration;

use eix_core::model_meta::{looks_like_chat_model, metadata_for, pattern_matches};
use eix_core::{Config, ModelInfo, ProviderKind, ProviderSource};
use futures_util::future::join_all;
use serde_json::Value;

use crate::auth::{Secret, Store};

const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// Hard stop for paginated catalogs. Anthropic and Gemini page in thousands,
/// so a few rounds cover any real account; this only bounds a misbehaving
/// server that keeps reporting another page.
const MAX_PAGES: usize = 10;
const PAGE_SIZE: usize = 1000;

pub async fn fetch_all(config: &Config, credentials: &Store) -> (Vec<ModelInfo>, Vec<String>) {
    let client = match reqwest::Client::builder()
        .user_agent(format!("eix/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(5))
        .timeout(FETCH_TIMEOUT)
        .build()
    {
        Ok(client) => client,
        Err(err) => return (Vec::new(), vec![format!("model catalog client: {err}")]),
    };

    let default_id = config.default_model().to_string();
    let results = join_all(config.provider_sources().into_iter().map(|source| {
        let client = client.clone();
        let default_id = default_id.clone();
        let credentials = credentials.clone();
        async move { fetch_source(&client, &source, &default_id, &credentials).await }
    }))
    .await;

    let mut models = Vec::new();
    let mut warnings = Vec::new();
    for result in results {
        match result {
            Ok(mut fetched) => models.append(&mut fetched),
            Err(warning) => warnings.push(warning),
        }
    }
    (models, warnings)
}

/// Resolve the credential for a catalog request.
///
/// A stored OAuth token is refreshed here rather than only on the chat path:
/// otherwise `/model` loses every model of an OAuth provider for as long as
/// the access token is expired. A refresh failure is not fatal, the stale
/// token is still tried and the provider's own 401 reaches the warning.
async fn resolve_secret(source: &ProviderSource, credentials: &Store) -> Option<Secret> {
    if let Some(key) = source
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
    {
        return Some(Secret::ApiKey(key.to_string()));
    }
    credentials.secret(&source.key).await
}

async fn fetch_source(
    client: &reqwest::Client,
    source: &ProviderSource,
    default_id: &str,
    credentials: &Store,
) -> Result<Vec<ModelInfo>, String> {
    let secret = resolve_secret(source, credentials).await;
    // A remote provider that names a key variable but has no key would only
    // spend a round trip to collect a 401. Local servers are probed anyway:
    // Ollama and vLLM usually need no credential at all.
    if secret.is_none() && source.expects_auth && !source.local {
        return Err(format!(
            "{}: no API key (run `eix auth login {}`)",
            source.key, source.key
        ));
    }

    let mut models = Vec::new();
    let mut cursor = Cursor::default();
    for _ in 0..MAX_PAGES {
        let url = page_url(source, &cursor);
        let request = authorize(
            client
                .get(&url)
                .header(reqwest::header::ACCEPT, "application/json"),
            source.kind,
            secret.as_ref(),
        );
        let response = request
            .send()
            .await
            .map_err(|err| format!("{}: {err}", source.key))?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("{}: HTTP {}", source.key, status.as_u16()));
        }
        let value: Value = response
            .json()
            .await
            .map_err(|err| format!("{}: invalid model list: {err}", source.key))?;
        models.extend(parse_models(&value, source, default_id));
        match next_page(&value, source.kind, &mut cursor) {
            Some(next) => cursor = next,
            None => break,
        }
    }
    Ok(models)
}

/// Where the next catalog page starts. Each protocol spells it differently.
#[derive(Debug, Default)]
struct Cursor {
    /// Anthropic `after_id`.
    after_id: Option<String>,
    /// Gemini `pageToken`.
    page_token: Option<String>,
}

fn page_url(source: &ProviderSource, cursor: &Cursor) -> String {
    let mut url = source.kind.models_endpoint(&source.base_url);
    match source.kind {
        ProviderKind::Gemini => {
            if !url.contains("pageSize=") {
                push_query(&mut url, &format!("pageSize={PAGE_SIZE}"));
            }
            if let Some(token) = &cursor.page_token {
                push_query(&mut url, &format!("pageToken={}", encode(token)));
            }
        }
        ProviderKind::Anthropic => {
            if !url.contains("limit=") {
                push_query(&mut url, &format!("limit={PAGE_SIZE}"));
            }
            if let Some(after) = &cursor.after_id {
                push_query(&mut url, &format!("after_id={}", encode(after)));
            }
        }
        // DeepSeek's `/models` takes no paging parameters, and an unknown
        // OpenAI-compatible server may reject one it does not understand.
        ProviderKind::OpenAi | ProviderKind::DeepSeek => {}
    }
    url
}

fn push_query(url: &mut String, pair: &str) {
    url.push(if url.contains('?') { '&' } else { '?' });
    url.push_str(pair);
}

/// Percent-encode the characters that can appear in a model id or page token
/// but are not safe in a query value.
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn next_page(value: &Value, kind: ProviderKind, cursor: &mut Cursor) -> Option<Cursor> {
    match kind {
        ProviderKind::Anthropic => {
            let more = value
                .get("has_more")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !more {
                return None;
            }
            // `last_id` is the documented cursor; fall back to the tail of the
            // page so a slightly older server still advances.
            let next = value
                .get("last_id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    value
                        .get("data")
                        .and_then(Value::as_array)
                        .and_then(|rows| rows.last())
                        .and_then(|row| row.get("id"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })?;
            if cursor.after_id.as_deref() == Some(next.as_str()) {
                return None;
            }
            Some(Cursor {
                after_id: Some(next),
                page_token: None,
            })
        }
        ProviderKind::Gemini => {
            let next = value
                .get("nextPageToken")
                .and_then(Value::as_str)
                .filter(|token| !token.is_empty())?
                .to_string();
            if cursor.page_token.as_deref() == Some(next.as_str()) {
                return None;
            }
            Some(Cursor {
                after_id: None,
                page_token: Some(next),
            })
        }
        ProviderKind::OpenAi | ProviderKind::DeepSeek => None,
    }
}

/// Attach the credential in the shape this protocol expects.
///
/// Anthropic and DeepSeek always need `anthropic-version`, whether the
/// credential is an API key or an OAuth Bearer token; sending the version only
/// for API keys is what made an OAuth catalog request fail with 400.
fn authorize(
    request: reqwest::RequestBuilder,
    kind: ProviderKind,
    secret: Option<&Secret>,
) -> reqwest::RequestBuilder {
    match kind {
        ProviderKind::Anthropic | ProviderKind::DeepSeek => {
            let request = request.header("anthropic-version", "2023-06-01");
            match secret {
                Some(Secret::ApiKey(key)) => request.header("x-api-key", key),
                Some(Secret::Bearer(token)) => request.bearer_auth(token),
                None => request,
            }
        }
        ProviderKind::Gemini => match secret {
            Some(Secret::ApiKey(key)) => request.header("x-goog-api-key", key),
            Some(Secret::Bearer(token)) => request.bearer_auth(token),
            None => request,
        },
        ProviderKind::OpenAi => match secret {
            Some(secret) => request.bearer_auth(secret.expose()),
            None => request,
        },
    }
}

fn parse_models(value: &Value, source: &ProviderSource, default_id: &str) -> Vec<ModelInfo> {
    let items = match source.kind {
        ProviderKind::Anthropic => value.get("data").and_then(Value::as_array),
        ProviderKind::Gemini => value.get("models").and_then(Value::as_array),
        ProviderKind::OpenAi | ProviderKind::DeepSeek => value
            .get("data")
            .and_then(Value::as_array)
            .or_else(|| value.get("models").and_then(Value::as_array))
            .or_else(|| value.as_array()),
    };
    let Some(items) = items else {
        return Vec::new();
    };

    let mut models = Vec::new();
    for item in items {
        if source.kind == ProviderKind::Gemini && !gemini_can_generate(item) {
            continue;
        }
        let Some(api_id) = api_id(item) else {
            continue;
        };
        let api_id = api_id.trim();
        if api_id.is_empty() {
            continue;
        }
        // The statically configured default already appears first in the
        // catalog; do not duplicate it.
        if source.default && api_id == default_id {
            continue;
        }
        if !wanted(source, item, api_id) {
            continue;
        }
        let id = format!("{}/{api_id}", source.key);
        let name = display_name(item, source.kind)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(api_id)
            .to_string();
        // A value from the provider's own catalog wins; the built-in table only
        // fills the gaps OpenAI and Anthropic leave.
        let known = metadata_for(api_id);
        let context = match source.kind {
            ProviderKind::Gemini => item
                .get("inputTokenLimit")
                .and_then(Value::as_u64)
                .map(|tokens| tokens as usize),
            _ => context_tokens(item),
        }
        .or_else(|| known.map(|meta| meta.context_tokens));
        let input_cost =
            price(item, "input", "prompt").or_else(|| known.map(|meta| meta.input_cost));
        let output_cost =
            price(item, "output", "completion").or_else(|| known.map(|meta| meta.output_cost));
        models.push(ModelInfo {
            id,
            api_model: Some(api_id.to_string()),
            name,
            provider: source.name.clone(),
            default: false,
            variants: variants(source, item),
            input_cost,
            output_cost,
            context_tokens: context,
        });
    }
    models
}

/// Gemini lists embedding and other non-chat models in the same collection.
/// A row without `generateContent` cannot answer a prompt.
fn gemini_can_generate(item: &Value) -> bool {
    item.get("supportedGenerationMethods")
        .and_then(Value::as_array)
        .is_none_or(|methods| {
            methods
                .iter()
                .any(|method| method.as_str() == Some("generateContent"))
        })
}

fn api_id(item: &Value) -> Option<String> {
    item.as_str()
        .map(str::to_string)
        .or_else(|| item.get("id").and_then(Value::as_str).map(str::to_string))
        .or_else(|| {
            item.get("name")
                .and_then(Value::as_str)
                .map(|name| name.strip_prefix("models/").unwrap_or(name).to_string())
        })
}

fn display_name(item: &Value, kind: ProviderKind) -> Option<&str> {
    match kind {
        ProviderKind::Anthropic => item.get("display_name").and_then(Value::as_str),
        ProviderKind::Gemini => item.get("displayName").and_then(Value::as_str),
        ProviderKind::OpenAi | ProviderKind::DeepSeek => {
            // OpenRouter reports `name`; plain OpenAI returns no name at all.
            item.get("name").and_then(Value::as_str)
        }
    }
}

/// Apply the provider's catalog filters.
///
/// `include_models` is an allowlist that also overrides the chat-model
/// heuristic, so a provider can surface a model the heuristic would hide.
/// `exclude_models` always wins.
fn wanted(source: &ProviderSource, item: &Value, api_id: &str) -> bool {
    if source
        .exclude_models
        .iter()
        .any(|pattern| pattern_matches(pattern, api_id))
    {
        return false;
    }
    if !source.include_models.is_empty() {
        return source
            .include_models
            .iter()
            .any(|pattern| pattern_matches(pattern, api_id));
    }
    if !looks_like_chat_model(api_id) {
        return false;
    }
    // OpenRouter marks the modalities; an image-only endpoint cannot take a
    // prompt either.
    !item
        .pointer("/architecture/input_modalities")
        .and_then(Value::as_array)
        .is_some_and(|modalities| {
            !modalities
                .iter()
                .any(|modality| modality.as_str() == Some("text"))
        })
}

/// Reasoning variants for one model.
///
/// An explicit provider list wins because it is the user's own statement.
/// Otherwise a provider that advertises `reasoning` in `supported_parameters`
/// (OpenRouter) gets the effort levels eix can send.
fn variants(source: &ProviderSource, item: &Value) -> Vec<String> {
    if !source.variants.is_empty() {
        return source.variants.clone();
    }
    let supports_reasoning = item
        .get("supported_parameters")
        .and_then(Value::as_array)
        .is_some_and(|params| {
            params
                .iter()
                .any(|param| param.as_str() == Some("reasoning"))
        });
    if supports_reasoning {
        return vec!["low".to_string(), "medium".to_string(), "high".to_string()];
    }
    Vec::new()
}

fn price(item: &Value, direct: &str, nested: &str) -> Option<f64> {
    if let Some(value) = item.get(direct).and_then(number) {
        return Some(value);
    }
    let value = item.get("pricing")?.get(nested)?;
    // OpenRouter reports USD per token as a string.
    number(value).map(|value| value * 1_000_000.0)
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

fn context_tokens(item: &Value) -> Option<usize> {
    ["context_length", "context_window", "max_context_length"]
        .iter()
        .find_map(|key| item.get(*key).and_then(Value::as_u64))
        .or_else(|| {
            item.get("top_provider")
                .and_then(|provider| provider.get("context_length"))
                .and_then(Value::as_u64)
        })
        .map(|tokens| tokens as usize)
}

/// Keep configured entries first and append fetched models that are not
/// already present under the same selection id.
pub fn merge(configured: Vec<ModelInfo>, fetched: Vec<ModelInfo>) -> Vec<ModelInfo> {
    let mut out = configured;
    for model in fetched {
        if !out.iter().any(|existing| existing.id == model.id) {
            out.push(model);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(key: &str, default: bool) -> ProviderSource {
        ProviderSource {
            key: key.to_string(),
            name: key.to_string(),
            kind: ProviderKind::OpenAi,
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            default,
            expects_auth: false,
            local: true,
            include_models: Vec::new(),
            exclude_models: Vec::new(),
            variants: Vec::new(),
        }
    }

    #[test]
    fn parses_openai_and_openrouter_metadata() {
        let value = serde_json::json!({
            "data": [
                {"id": "current", "name": "Current"},
                {"id": "openai/gpt-5", "name": "GPT-5",
                 "context_length": 400000,
                 "pricing": {"prompt": "0.00000125", "completion": "0.00001"}},
                {"id": ""}
            ]
        });
        let models = parse_models(&value, &source("openai", true), "current");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "openai/openai/gpt-5");
        assert_eq!(models[0].api_model.as_deref(), Some("openai/gpt-5"));
        assert_eq!(models[0].name, "GPT-5");
        assert_eq!(models[0].context_tokens, Some(400_000));
        assert_eq!(models[0].input_cost, Some(1.25));
        assert_eq!(models[0].output_cost, Some(10.0));

        let named = parse_models(&value, &source("router", false), "current");
        assert_eq!(named.len(), 2);
        assert_eq!(named[0].id, "router/current");
        assert_eq!(named[0].api_model.as_deref(), Some("current"));
        assert_eq!(named[1].id, "router/openai/gpt-5");
        assert_eq!(named[1].api_model.as_deref(), Some("openai/gpt-5"));
    }

    #[test]
    fn parses_anthropic_and_gemini_catalogs() {
        let mut anthropic = source("claude", false);
        anthropic.kind = ProviderKind::Anthropic;
        let value = serde_json::json!({
            "data": [
                {"id": "claude-sonnet-4", "display_name": "Claude Sonnet 4"},
                {"id": ""}
            ]
        });
        let models = parse_models(&value, &anthropic, "unused");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "claude/claude-sonnet-4");
        assert_eq!(models[0].api_model.as_deref(), Some("claude-sonnet-4"));
        assert_eq!(models[0].name, "Claude Sonnet 4");
        // Anthropic reports no window or price; the built-in hint fills both.
        assert_eq!(models[0].context_tokens, Some(200_000));
        assert_eq!(models[0].input_cost, Some(3.0));

        let mut gemini = source("google", false);
        gemini.kind = ProviderKind::Gemini;
        let value = serde_json::json!({
            "models": [
                {"name": "models/gemini-2.5-pro", "displayName": "Gemini 2.5 Pro",
                 "inputTokenLimit": 1048576,
                 "supportedGenerationMethods": ["generateContent", "countTokens"]},
                {"name": "models/text-embedding-004",
                 "supportedGenerationMethods": ["embedContent"]}
            ]
        });
        let models = parse_models(&value, &gemini, "unused");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "google/gemini-2.5-pro");
        assert_eq!(models[0].api_model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(models[0].name, "Gemini 2.5 Pro");
        assert_eq!(models[0].context_tokens, Some(1_048_576));
    }

    /// A Gemini row with no `supportedGenerationMethods` is still a chat model:
    /// older servers omit the field entirely.
    #[test]
    fn gemini_keeps_rows_without_method_metadata() {
        let mut gemini = source("google", false);
        gemini.kind = ProviderKind::Gemini;
        let value = serde_json::json!({
            "models": [{"name": "models/gemini-1.5-flash"}]
        });
        assert_eq!(parse_models(&value, &gemini, "unused").len(), 1);
    }

    #[test]
    fn non_chat_and_filtered_rows_are_dropped() {
        let value = serde_json::json!({
            "data": [
                {"id": "gpt-5"},
                {"id": "text-embedding-3-large"},
                {"id": "whisper-1"},
                {"id": "dall-e-3"},
                {"id": "internal-preview"}
            ]
        });
        let mut openai = source("openai", false);
        openai.exclude_models = vec!["internal".into()];
        let ids: Vec<String> = parse_models(&value, &openai, "unused")
            .into_iter()
            .filter_map(|model| model.api_model)
            .collect();
        assert_eq!(ids, vec!["gpt-5"]);

        // An include list overrides the chat heuristic in both directions.
        let mut only_embeddings = source("openai", false);
        only_embeddings.include_models = vec!["embedding".into(), "gpt-5".into()];
        let ids: Vec<String> = parse_models(&value, &only_embeddings, "unused")
            .into_iter()
            .filter_map(|model| model.api_model)
            .collect();
        assert_eq!(ids, vec!["gpt-5", "text-embedding-3-large"]);
    }

    #[test]
    fn variants_come_from_the_provider_or_the_catalog() {
        let router = serde_json::json!({
            "data": [{
                "id": "openai/gpt-5",
                "supported_parameters": ["tools", "reasoning"]
            }]
        });
        let models = parse_models(&router, &source("router", false), "unused");
        assert_eq!(models[0].variants, vec!["low", "medium", "high"]);

        let plain = serde_json::json!({ "data": [{"id": "openai/gpt-5"}] });
        assert!(parse_models(&plain, &source("router", false), "unused")[0]
            .variants
            .is_empty());

        let mut configured = source("router", false);
        configured.variants = vec!["max".into()];
        assert_eq!(
            parse_models(&router, &configured, "unused")[0].variants,
            vec!["max"]
        );
    }

    #[test]
    fn image_only_rows_are_dropped() {
        let value = serde_json::json!({
            "data": [
                {"id": "vision-chat"},
                {"id": "flux-image", "architecture": {"input_modalities": ["image"]}}
            ]
        });
        let ids: Vec<String> = parse_models(&value, &source("router", false), "unused")
            .into_iter()
            .filter_map(|model| model.api_model)
            .collect();
        assert_eq!(ids, vec!["vision-chat"]);
    }

    #[test]
    fn pages_follow_each_protocol() {
        let mut anthropic = source("claude", false);
        anthropic.kind = ProviderKind::Anthropic;
        anthropic.base_url = "https://api.anthropic.com".into();
        assert_eq!(
            page_url(&anthropic, &Cursor::default()),
            "https://api.anthropic.com/v1/models?limit=1000"
        );
        let mut cursor = Cursor::default();
        let first = serde_json::json!({
            "data": [{"id": "a"}], "has_more": true, "last_id": "a"
        });
        let next = next_page(&first, ProviderKind::Anthropic, &mut cursor).expect("next page");
        assert_eq!(
            page_url(&anthropic, &next),
            "https://api.anthropic.com/v1/models?limit=1000&after_id=a"
        );
        // A server that repeats its cursor stops instead of looping.
        let mut cursor = Cursor {
            after_id: Some("a".into()),
            page_token: None,
        };
        assert!(next_page(&first, ProviderKind::Anthropic, &mut cursor).is_none());
        let done = serde_json::json!({ "data": [{"id": "b"}], "has_more": false });
        assert!(next_page(&done, ProviderKind::Anthropic, &mut Cursor::default()).is_none());

        let mut gemini = source("google", false);
        gemini.kind = ProviderKind::Gemini;
        gemini.base_url = "https://generativelanguage.googleapis.com/v1beta".into();
        assert_eq!(
            page_url(&gemini, &Cursor::default()),
            "https://generativelanguage.googleapis.com/v1beta/models?pageSize=1000"
        );
        let token = serde_json::json!({ "models": [], "nextPageToken": "t/1" });
        let next = next_page(&token, ProviderKind::Gemini, &mut Cursor::default()).expect("token");
        assert_eq!(
            page_url(&gemini, &next),
            "https://generativelanguage.googleapis.com/v1beta/models?pageSize=1000&pageToken=t%2F1"
        );

        // OpenAI-compatible servers are never paged: a second request would
        // repeat the same list.
        assert!(next_page(&first, ProviderKind::OpenAi, &mut Cursor::default()).is_none());
    }

    #[test]
    fn merge_keeps_configured_rows_first() {
        let configured = vec![ModelInfo {
            id: "openai/current".into(),
            api_model: None,
            name: "current".into(),
            provider: "openai".into(),
            default: true,
            variants: Vec::new(),
            input_cost: None,
            output_cost: None,
            context_tokens: None,
        }];
        let fetched = vec![
            ModelInfo {
                id: "openai/current".into(),
                api_model: Some("current".into()),
                name: "duplicate".into(),
                provider: "openai".into(),
                default: false,
                variants: Vec::new(),
                input_cost: None,
                output_cost: None,
                context_tokens: None,
            },
            ModelInfo {
                id: "router/new".into(),
                api_model: Some("new".into()),
                name: "new".into(),
                provider: "router".into(),
                default: false,
                variants: Vec::new(),
                input_cost: None,
                output_cost: None,
                context_tokens: None,
            },
        ];
        let merged = merge(configured, fetched);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].id, "openai/current");
        assert_eq!(merged[1].id, "router/new");
    }

    use crate::auth::{Credential, CredentialKind};
    use std::sync::{Arc, Mutex as StdMutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Accept one connection per body, record every request head, and answer
    /// with the matching JSON document.
    async fn serve(listener: TcpListener, bodies: Vec<String>, seen: Arc<StdMutex<Vec<String>>>) {
        for body in bodies {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut raw = Vec::new();
            let mut buf = [0u8; 2048];
            loop {
                let Ok(read) = stream.read(&mut buf).await else {
                    return;
                };
                if read == 0 {
                    return;
                }
                raw.extend_from_slice(&buf[..read]);
                if raw.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
                if raw.len() > 64 * 1024 {
                    return;
                }
            }
            seen.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&raw).to_string());
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.flush().await;
        }
    }

    fn oauth_credential(token: &str) -> Credential {
        Credential {
            kind: CredentialKind::OAuth,
            api_key: None,
            access_token: Some(token.to_string()),
            refresh_token: None,
            // Far enough out that `usable_cached` does not try to refresh.
            expires_at: Some(u64::MAX / 2),
            token_endpoint: String::new(),
            client_id: String::new(),
            client_secret: None,
            scope: None,
            extra_token_params: Default::default(),
            created_at: 0,
        }
    }

    fn store() -> Store {
        Store::new(std::env::temp_dir().join(format!("eix-catalog-test-{}", uuid::Uuid::new_v4())))
    }

    fn head_has(head: &str, needle: &str) -> bool {
        head.lines().any(|line| line.eq_ignore_ascii_case(needle))
    }

    /// An OAuth Bearer token also needs `anthropic-version`: the native
    /// Messages catalog rejects a request without it, which used to leave every
    /// model of an OAuth Anthropic provider undiscoverable.
    #[tokio::test]
    async fn anthropic_bearer_keeps_the_version_header() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let server = tokio::spawn(serve(
            listener,
            vec![
                r#"{"data":[{"id":"claude-sonnet-4","display_name":"Claude Sonnet 4"}]}"#
                    .to_string(),
            ],
            Arc::clone(&seen),
        ));

        let credentials = store();
        credentials
            .save("claude", &oauth_credential("oauth-token"))
            .unwrap();
        let mut source = source("claude", false);
        source.kind = ProviderKind::Anthropic;
        source.base_url = format!("http://{addr}");

        let models = fetch_source(&reqwest::Client::new(), &source, "unused", &credentials)
            .await
            .expect("catalog");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].api_model.as_deref(), Some("claude-sonnet-4"));

        let head = seen.lock().unwrap()[0].clone();
        assert!(
            head_has(&head, "anthropic-version: 2023-06-01"),
            "missing version header:\n{head}"
        );
        assert!(
            head_has(&head, "authorization: Bearer oauth-token"),
            "missing bearer:\n{head}"
        );
        assert!(
            !head.to_ascii_lowercase().contains("x-api-key"),
            "a Bearer token must not be sent as x-api-key:\n{head}"
        );
        server.abort();
    }

    /// An API key uses the vendor's own header, and the catalog follows
    /// `has_more` / `last_id` until the provider says it is done.
    #[tokio::test]
    async fn anthropic_api_key_pages_until_has_more_is_false() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let server = tokio::spawn(serve(
            listener,
            vec![
                r#"{"data":[{"id":"claude-a"}],"has_more":true,"last_id":"claude-a"}"#.to_string(),
                r#"{"data":[{"id":"claude-b"}],"has_more":false}"#.to_string(),
            ],
            Arc::clone(&seen),
        ));

        let credentials = store();
        credentials.save_api_key("claude", "sk-ant").unwrap();
        let mut source = source("claude", false);
        source.kind = ProviderKind::Anthropic;
        source.base_url = format!("http://{addr}");

        let models = fetch_source(&reqwest::Client::new(), &source, "unused", &credentials)
            .await
            .expect("catalog");
        let ids: Vec<&str> = models
            .iter()
            .filter_map(|model| model.api_model.as_deref())
            .collect();
        assert_eq!(ids, vec!["claude-a", "claude-b"]);

        let heads = seen.lock().unwrap();
        assert_eq!(heads.len(), 2, "expected two catalog pages");
        assert!(head_has(&heads[0], "x-api-key: sk-ant"), "{}", heads[0]);
        assert!(
            !heads[0].to_ascii_lowercase().contains("authorization:"),
            "an API key must not also be sent as a Bearer token:\n{}",
            heads[0]
        );
        assert!(
            heads[1].contains("after_id=claude-a"),
            "second page must carry the cursor:\n{}",
            heads[1]
        );
        server.abort();
    }

    /// Gemini carries the key in `x-goog-api-key` and follows `nextPageToken`.
    #[tokio::test]
    async fn gemini_uses_its_key_header_and_follows_page_tokens() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let server = tokio::spawn(serve(
            listener,
            vec![
                r#"{"models":[{"name":"models/gemini-2.5-pro","supportedGenerationMethods":["generateContent"]}],"nextPageToken":"page-2"}"#.to_string(),
                r#"{"models":[{"name":"models/gemini-2.5-flash","supportedGenerationMethods":["generateContent"]}]}"#.to_string(),
            ],
            Arc::clone(&seen),
        ));

        let credentials = store();
        credentials.save_api_key("google", "goog-key").unwrap();
        let mut source = source("google", false);
        source.kind = ProviderKind::Gemini;
        source.base_url = format!("http://{addr}/v1beta");

        let models = fetch_source(&reqwest::Client::new(), &source, "unused", &credentials)
            .await
            .expect("catalog");
        let ids: Vec<&str> = models
            .iter()
            .filter_map(|model| model.api_model.as_deref())
            .collect();
        assert_eq!(ids, vec!["gemini-2.5-pro", "gemini-2.5-flash"]);

        let heads = seen.lock().unwrap();
        assert!(
            head_has(&heads[0], "x-goog-api-key: goog-key"),
            "{}",
            heads[0]
        );
        assert!(heads[0].contains("pageSize=1000"), "{}", heads[0]);
        assert!(heads[1].contains("pageToken=page-2"), "{}", heads[1]);
        server.abort();
    }

    /// A remote provider that names a key variable but has none would only
    /// spend a round trip on a guaranteed 401.
    #[tokio::test]
    async fn a_remote_provider_without_a_key_is_skipped() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut source = source("remote", false);
        source.base_url = format!("http://{addr}/v1");
        source.expects_auth = true;
        source.local = false;

        let error = fetch_source(&reqwest::Client::new(), &source, "unused", &store())
            .await
            .expect_err("a missing key must be reported");
        assert!(error.contains("no API key"), "{error}");
        assert!(
            tokio::time::timeout(Duration::from_millis(200), listener.accept())
                .await
                .is_err(),
            "no request should have been sent"
        );
    }

    /// A local server needs no key: Ollama and vLLM answer unauthenticated, and
    /// the built-in table still supplies a window for a known family.
    #[tokio::test]
    async fn a_local_provider_is_probed_without_a_key() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let server = tokio::spawn(serve(
            listener,
            vec![r#"{"data":[{"id":"qwen2.5-coder:7b"}]}"#.to_string()],
            Arc::clone(&seen),
        ));
        let mut source = source("ollama", false);
        source.base_url = format!("http://{addr}/v1");
        source.local = true;

        let models = fetch_source(&reqwest::Client::new(), &source, "unused", &store())
            .await
            .expect("catalog");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].context_tokens, Some(32_768));
        let heads = seen.lock().unwrap();
        assert!(
            !heads[0].to_ascii_lowercase().contains("authorization:"),
            "{}",
            heads[0]
        );
        server.abort();
    }
}
