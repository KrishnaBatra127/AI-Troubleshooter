use crate::llm::{
    default_system_instructions, strip_markdown_fences, HttpLlmClient, HttpLlmConfig, LlmDecision,
    LlmError, LlmRequest, Observation, RawCompletion,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Cached one-time model probe result. Never stores the raw API key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProfile {
    pub provider: String,
    pub api_url: String,
    pub model: String,
    pub ok: bool,
    pub valid_json: bool,
    pub prompt_tokens: Option<u32>,
    pub completion_tokens: Option<u32>,
    pub reasoning_tokens: Option<u32>,
    pub finish_reason: Option<String>,
    pub recommended_max_tokens: Option<u32>,
    pub error: Option<String>,
    pub tested_at: String,
}

/// Returns true if `cache_path` holds a valid `ModelProfile` matching `(provider, api_url, model)`.
pub fn load_cached_profile(config: &HttpLlmConfig, cache_path: &Path) -> Option<ModelProfile> {
    let raw = fs::read_to_string(cache_path).ok()?;
    let profile: ModelProfile = serde_json::from_str(&raw).ok()?;
    if profile.provider == config.provider.as_str()
        && profile.api_url == config.api_url
        && profile.model == config.model
    {
        Some(profile)
    } else {
        None
    }
}

/// Loads a cached `ModelProfile` matching `(provider, api_url, model)` unless `force_retest`
/// is true; otherwise sends ONE tiny synthetic probe request and persists the result.
pub fn load_or_run_probe(
    config: &HttpLlmConfig,
    cache_path: &Path,
    force_retest: bool,
) -> ModelProfile {
    let (profile, _cache_hit) =
        load_or_run_probe_with(config, cache_path, force_retest, |cfg, req| {
            let client = HttpLlmClient::new(cfg.clone());
            client.complete_raw(req)
        });
    profile
}

fn load_or_run_probe_with<F>(
    config: &HttpLlmConfig,
    cache_path: &Path,
    force_retest: bool,
    runner: F,
) -> (ModelProfile, bool)
where
    F: FnOnce(&HttpLlmConfig, &LlmRequest) -> Result<RawCompletion, LlmError>,
{
    if !force_retest {
        if let Some(cached) = load_cached_profile(config, cache_path) {
            return (cached, true);
        }
    }

    let request = build_synthetic_probe_request();
    let profile = match runner(config, &request) {
        Ok(raw) => profile_from_completion(config, &raw),
        Err(err) => ModelProfile {
            provider: config.provider.as_str().to_string(),
            api_url: config.api_url.clone(),
            model: config.model.clone(),
            ok: false,
            valid_json: false,
            prompt_tokens: None,
            completion_tokens: None,
            reasoning_tokens: None,
            finish_reason: None,
            recommended_max_tokens: None,
            error: Some(config.scrub_error(&err.0)),
            tested_at: unix_timestamp_string(),
        },
    };

    let _ = save_profile(cache_path, &profile);
    (profile, false)
}

fn build_synthetic_probe_request() -> LlmRequest {
    LlmRequest {
        app_name: "Model Probe".to_string(),
        step: 1,
        max_steps: 1,
        system_instructions: default_system_instructions(),
        tools: Vec::new(),
        observations: vec![Observation {
            step: 1,
            kind: "synthetic_probe".to_string(),
            tool_name: None,
            payload: json!({
                "instruction": "Synthetic connectivity check. Respond with {\"decision\":\"done\",\"summary\":\"probe ok\"}."
            }),
        }],
    }
}

fn profile_from_completion(config: &HttpLlmConfig, raw: &RawCompletion) -> ModelProfile {
    let cleaned = strip_markdown_fences(&raw.text);
    let parse_result = serde_json::from_str::<LlmDecision>(cleaned);
    let valid_json = parse_result.is_ok();
    let truncated = is_length_truncated(raw.usage.finish_reason.as_deref());

    let recommended_max_tokens = compute_recommended_max_tokens(
        raw.usage.completion_tokens,
        raw.usage.reasoning_tokens,
        truncated,
        valid_json,
    );

    let (ok, error) = match parse_result {
        Ok(_) if !truncated => (true, None),
        Ok(_) => (
            false,
            Some(
                "Response finish_reason indicates output truncation; raise max_tokens."
                    .to_string(),
            ),
        ),
        Err(e) if truncated => (
            false,
            Some(config.scrub_error(&format!(
                "Response was truncated (finish_reason={}) before completing valid JSON: {}",
                raw.usage.finish_reason.as_deref().unwrap_or("length"),
                e
            ))),
        ),
        Err(e) => (
            false,
            Some(config.scrub_error(&format!("Response was not valid decision JSON: {}", e))),
        ),
    };

    ModelProfile {
        provider: config.provider.as_str().to_string(),
        api_url: config.api_url.clone(),
        model: config.model.clone(),
        ok,
        valid_json,
        prompt_tokens: raw.usage.prompt_tokens,
        completion_tokens: raw.usage.completion_tokens,
        reasoning_tokens: raw.usage.reasoning_tokens,
        finish_reason: raw.usage.finish_reason.clone(),
        recommended_max_tokens,
        error,
        tested_at: unix_timestamp_string(),
    }
}

pub fn is_length_truncated(finish_reason: Option<&str>) -> bool {
    matches!(
        finish_reason.map(|s| s.to_ascii_lowercase()).as_deref(),
        Some("length") | Some("max_tokens")
    )
}

fn compute_recommended_max_tokens(
    completion_tokens: Option<u32>,
    reasoning_tokens: Option<u32>,
    truncated: bool,
    valid_json: bool,
) -> Option<u32> {
    if truncated {
        let observed = completion_tokens
            .unwrap_or(0)
            .max(reasoning_tokens.unwrap_or(0))
            .max(1024);
        return Some(observed.saturating_mul(2).max(2048));
    }

    if valid_json {
        let observed = completion_tokens
            .unwrap_or(0)
            .max(reasoning_tokens.unwrap_or(0));
        return Some(observed.saturating_mul(4).max(512));
    }

    None
}

fn save_profile(path: &Path, profile: &ModelProfile) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let bytes = serde_json::to_vec_pretty(profile)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    file.write_all(&bytes)?;
    file.flush()?;
    Ok(())
}

fn unix_timestamp_string() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|_| "0".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{parse_gemini_response, parse_openai_response, Provider, UsageStats};
    use std::cell::Cell;

    fn test_config(model: &str, api_key: &str) -> HttpLlmConfig {
        HttpLlmConfig::for_test(
            Provider::OpenAiCompatible,
            "https://api.example.com/v1/chat/completions",
            model,
            api_key,
        )
    }

    fn temp_cache_path(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("ai_troubleshooter_{}.json", name));
        let _ = fs::remove_file(&p);
        p
    }

    #[test]
    fn cache_hit_skips_http_and_miss_on_different_model_triggers_probe() {
        let cache = temp_cache_path("model_probe_cache");
        let calls = Cell::new(0usize);

        let cfg1 = test_config("llama-3.3-70b-versatile", "sk-test-never-saved");
        let (p1, hit1) = load_or_run_probe_with(&cfg1, &cache, false, |_c, _r| {
            calls.set(calls.get() + 1);
            Ok(RawCompletion {
                text: r#"{"decision":"done","summary":"probe ok"}"#.to_string(),
                usage: UsageStats {
                    prompt_tokens: Some(120),
                    completion_tokens: Some(18),
                    reasoning_tokens: None,
                    finish_reason: Some("stop".to_string()),
                },
            })
        });
        assert!(!hit1);
        assert!(p1.ok);
        assert_eq!(calls.get(), 1);

        // Same (provider, api_url, model) -> cache hit, 0 extra HTTP calls.
        let (p2, hit2) = load_or_run_probe_with(&cfg1, &cache, false, |_c, _r| {
            calls.set(calls.get() + 1);
            panic!("runner must not be called on cache hit");
        });
        assert!(hit2);
        assert_eq!(p2, p1);
        assert_eq!(calls.get(), 1);

        // Different model -> cache miss, triggers fresh probe.
        let cfg2 = test_config("gpt-4o-mini", "sk-test-never-saved");
        let (p3, hit3) = load_or_run_probe_with(&cfg2, &cache, false, |_c, _r| {
            calls.set(calls.get() + 1);
            Ok(RawCompletion {
                text: r#"{"decision":"done","summary":"probe ok"}"#.to_string(),
                usage: UsageStats {
                    prompt_tokens: Some(115),
                    completion_tokens: Some(16),
                    reasoning_tokens: Some(42),
                    finish_reason: Some("stop".to_string()),
                },
            })
        });
        assert!(!hit3);
        assert_eq!(p3.model, "gpt-4o-mini");
        assert_eq!(p3.reasoning_tokens, Some(42));
        assert_eq!(calls.get(), 2);

        let _ = fs::remove_file(&cache);
    }

    #[test]
    fn model_profile_json_never_contains_api_key() {
        let secret = "gsk_super_secret_probe_key_999";
        let cache = temp_cache_path("model_probe_no_secret");
        let cfg = test_config("llama-3.1-8b-instant", secret);

        let (profile, _) = load_or_run_probe_with(&cfg, &cache, true, |_c, _r| {
            Err(LlmError(format!("HTTP 401 Unauthorized: bad key {}", secret)))
        });

        assert!(!profile.ok);
        let serialized = fs::read_to_string(&cache).expect("cache file should exist");
        assert!(!serialized.contains(secret));
        assert!(serialized.contains("[REDACTED_SECRET]"));
        let _ = fs::remove_file(&cache);
    }

    #[test]
    fn parses_usage_and_finish_reason_with_and_without_reasoning_tokens() {
        let without_reasoning = json!({
            "choices": [{
                "message": { "content": "{\"decision\":\"done\",\"summary\":\"ok\"}" },
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 95,
                "completion_tokens": 12
            }
        });
        let r1 = parse_openai_response(&without_reasoning).unwrap();
        assert_eq!(r1.usage.prompt_tokens, Some(95));
        assert_eq!(r1.usage.completion_tokens, Some(12));
        assert_eq!(r1.usage.reasoning_tokens, None);
        assert_eq!(r1.usage.finish_reason.as_deref(), Some("stop"));

        let with_reasoning = json!({
            "choices": [{
                "message": { "content": "{\"decision\":\"done\",\"summary\":\"ok\"}" },
                "finish_reason": "length"
            }],
            "usage": {
                "prompt_tokens": 140,
                "completion_tokens": 512,
                "completion_tokens_details": {
                    "reasoning_tokens": 490
                }
            }
        });
        let r2 = parse_openai_response(&with_reasoning).unwrap();
        assert_eq!(r2.usage.prompt_tokens, Some(140));
        assert_eq!(r2.usage.completion_tokens, Some(512));
        assert_eq!(r2.usage.reasoning_tokens, Some(490));
        assert_eq!(r2.usage.finish_reason.as_deref(), Some("length"));

        let cfg = test_config("reasoning-model", "sk-dummy");
        let prof = profile_from_completion(&cfg, &r2);
        assert!(!prof.ok);
        assert!(prof.recommended_max_tokens.unwrap_or(0) >= 2048);

        let gemini = json!({
            "candidates": [{
                "content": { "parts": [{ "text": "{\"decision\":\"done\",\"summary\":\"ok\"}" }] },
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 80,
                "candidatesTokenCount": 14,
                "thoughtsTokenCount": 64
            }
        });
        let rg = parse_gemini_response(&gemini).unwrap();
        assert_eq!(rg.usage.prompt_tokens, Some(80));
        assert_eq!(rg.usage.completion_tokens, Some(14));
        assert_eq!(rg.usage.reasoning_tokens, Some(64));
        assert_eq!(rg.usage.finish_reason.as_deref(), Some("STOP"));
    }
}
