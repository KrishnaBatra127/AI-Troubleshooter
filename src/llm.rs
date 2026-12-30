use crate::manifest::ToolSpec;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::env;
use std::fmt;
use std::time::Duration;

#[derive(Debug, Clone, Serialize)]
pub struct Observation {
    pub step: usize,
    pub kind: String,
    pub tool_name: Option<String>,
    pub payload: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct LlmRequest {
    pub app_name: String,
    pub step: usize,
    pub max_steps: usize,
    pub system_instructions: String,
    pub tools: Vec<ToolSpec>,
    pub observations: Vec<Observation>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum LlmDecision {
    CallTool {
        tool_name: String,
        #[serde(default = "empty_object")]
        arguments: Value,
        reasoning: String,
    },
    ProposeFix {
        tool_name: String,
        #[serde(default = "empty_object")]
        arguments: Value,
        what_found: String,
        what_to_do: String,
        expected_outcome: String,
    },
    Done {
        summary: String,
    },
    Escalate {
        reason: String,
    },
}

fn empty_object() -> Value {
    json!({})
}

#[derive(Debug)]
pub struct LlmError(pub String);

impl fmt::Display for LlmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LLM error: {}", self.0)
    }
}

impl std::error::Error for LlmError {}

pub trait LlmClient {
    fn name(&self) -> &str;
    fn decide(&self, request: &LlmRequest) -> Result<LlmDecision, LlmError>;
}

/// Deterministic offline LLM client for `--mock` and `--mock-revert` modes.
/// Walks through the Laptop Power Switcher scenario without spending API credits.
#[derive(Debug, Default)]
pub struct MockLlmClient {
    /// When true, proposes retrying `pause_vendor_service` after a failed verification
    /// so the harness's duplicate-action blocker is exercised.
    pub retry_on_revert: bool,
}

impl MockLlmClient {
    pub fn new(retry_on_revert: bool) -> Self {
        Self { retry_on_revert }
    }
}

impl LlmClient for MockLlmClient {
    fn name(&self) -> &str {
        if self.retry_on_revert {
            "MockLlmClient (offline, revert scenario)"
        } else {
            "MockLlmClient (offline)"
        }
    }

    fn decide(&self, request: &LlmRequest) -> Result<LlmDecision, LlmError> {
        // Inspect the most recent observation to decide the next step.
        let latest = request.observations.last();

        if let Some(obs) = latest {
            if obs.kind == "action_skipped" {
                return Ok(LlmDecision::Escalate {
                    reason: "User skipped the recommended fix; escalating with manual instructions (open Armoury Crate and disable the battery refresh-rate override).".into(),
                });
            }
            if obs.kind == "verification_result" {
                let stuck = obs
                    .payload
                    .get("fix_stuck")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if stuck {
                    let hz = obs
                        .payload
                        .get("current_refresh_rate_hz")
                        .and_then(Value::as_u64)
                        .unwrap_or(60);
                    return Ok(LlmDecision::Done {
                        summary: format!(
                            "Verified on battery: ArmouryCrateControlInterface is paused and display refresh rate settled at {}Hz.",
                            hz
                        ),
                    });
                } else if self.retry_on_revert {
                    let hz = obs
                        .payload
                        .get("current_refresh_rate_hz")
                        .and_then(Value::as_u64)
                        .unwrap_or(165);
                    return Ok(LlmDecision::ProposeFix {
                        tool_name: "pause_vendor_service".into(),
                        arguments: json!({
                            "service_name": "ArmouryCrateControlInterface"
                        }),
                        what_found: format!(
                            "Refresh rate reverted back to {}Hz during verification.",
                            hz
                        ),
                        what_to_do: "Retry pausing ArmouryCrateControlInterface.".into(),
                        expected_outcome: "Display refresh rate drops to 60Hz on battery.".into(),
                    });
                } else {
                    return Ok(LlmDecision::Escalate {
                        reason: "The refresh-rate override returned after pausing ArmouryCrateControlInterface. Escalating for manual review.".into(),
                    });
                }
            }
        }

        // Look for the latest power environment snapshot.
        let env_snapshot = request
            .observations
            .iter()
            .rev()
            .find(|o| o.tool_name.as_deref() == Some("get_power_environment"));

        let Some(env) = env_snapshot else {
            return Ok(LlmDecision::CallTool {
                tool_name: "get_power_environment".into(),
                arguments: json!({}),
                reasoning: "Gather read-only power, GPU, and vendor service diagnostics first.".into(),
            });
        };

        let override_active = env
            .payload
            .get("refresh_rate_override_detected")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let current_hz = env
            .payload
            .get("current_refresh_rate_hz")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let target_hz = env
            .payload
            .get("target_battery_refresh_hz")
            .and_then(Value::as_u64)
            .unwrap_or(60);

        if override_active && current_hz != target_hz {
            return Ok(LlmDecision::ProposeFix {
                tool_name: "pause_vendor_service".into(),
                arguments: json!({
                    "service_name": "ArmouryCrateControlInterface"
                }),
                what_found: format!(
                    "Laptop is on battery, but ArmouryCrateControlInterface (Event ID 10016) is forcing the display to {}Hz instead of the target {}Hz.",
                    current_hz, target_hz
                ),
                what_to_do: "Temporarily pause the ArmouryCrateControlInterface background service so Laptop Power Switcher can keep your battery refresh rate profile.".into(),
                expected_outcome: format!(
                    "Display refresh rate drops from {}Hz to {}Hz on battery and stays there.",
                    current_hz, target_hz
                ),
            });
        }

        Ok(LlmDecision::Done {
            summary: format!(
                "Display refresh rate is already {}Hz with no conflicting vendor override active.",
                current_hz
            ),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    OpenAiCompatible,
    Gemini,
}

impl Provider {
    pub fn as_str(&self) -> &'static str {
        match self {
            Provider::OpenAiCompatible => "openai",
            Provider::Gemini => "gemini",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageStats {
    pub prompt_tokens: Option<u32>,
    pub completion_tokens: Option<u32>,
    pub reasoning_tokens: Option<u32>,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RawCompletion {
    pub text: String,
    pub usage: UsageStats,
}

#[derive(Debug, Clone)]
pub struct HttpLlmConfig {
    pub provider: Provider,
    pub api_url: String,
    pub model: String,
    api_key: String,
}

impl HttpLlmConfig {
    /// Load configuration purely from environment variables (no hardcoded keys).
    ///
    /// Env vars:
    /// - `TROUBLESHOOTER_PROVIDER`: `openai` (default) or `gemini`
    /// - `TROUBLESHOOTER_API_KEY` (falls back to `OPENAI_API_KEY` or `GEMINI_API_KEY`)
    /// - `TROUBLESHOOTER_MODEL` (optional override)
    /// - `TROUBLESHOOTER_API_URL` (optional override for OpenAI-compatible gateways/Ollama)
    pub fn from_env() -> Result<Self, LlmError> {
        let provider_raw = env::var("TROUBLESHOOTER_PROVIDER")
            .unwrap_or_else(|_| "openai".to_string())
            .to_ascii_lowercase();

        let provider = match provider_raw.as_str() {
            "openai" | "openai-compatible" | "openai_compatible" => Provider::OpenAiCompatible,
            "gemini" => Provider::Gemini,
            other => {
                return Err(LlmError(format!(
                    "unsupported TROUBLESHOOTER_PROVIDER '{}' (expected 'openai' or 'gemini')",
                    other
                )));
            }
        };

        let api_key = env::var("TROUBLESHOOTER_API_KEY")
            .ok()
            .filter(|k| !k.trim().is_empty())
            .or_else(|| match provider {
                Provider::OpenAiCompatible => env::var("OPENAI_API_KEY").ok(),
                Provider::Gemini => env::var("GEMINI_API_KEY").ok(),
            })
            .filter(|k| !k.trim().is_empty())
            .ok_or_else(|| {
                let fallback = match provider {
                    Provider::OpenAiCompatible => "OPENAI_API_KEY",
                    Provider::Gemini => "GEMINI_API_KEY",
                };
                LlmError(format!(
                    "missing API key: set TROUBLESHOOTER_API_KEY or {} (or run with --mock)",
                    fallback
                ))
            })?;

        let model = env::var("TROUBLESHOOTER_MODEL")
            .ok()
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| match provider {
                Provider::OpenAiCompatible => "gpt-4o-mini".to_string(),
                Provider::Gemini => "gemini-2.5-flash".to_string(),
            });

        let api_url = env::var("TROUBLESHOOTER_API_URL")
            .ok()
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| match provider {
                Provider::OpenAiCompatible => {
                    "https://api.openai.com/v1/chat/completions".to_string()
                }
                Provider::Gemini => format!(
                    "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
                    model
                ),
            });

        Ok(Self {
            provider,
            api_url,
            model,
            api_key,
        })
    }
}

pub struct HttpLlmClient {
    config: HttpLlmConfig,
    agent: ureq::Agent,
}

impl HttpLlmClient {
    pub fn new(config: HttpLlmConfig) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(30))
            .build();
        Self { config, agent }
    }

    pub fn from_env() -> Result<Self, LlmError> {
        Ok(Self::new(HttpLlmConfig::from_env()?))
    }

    pub fn complete_raw(&self, request: &LlmRequest) -> Result<RawCompletion, LlmError> {
        match self.config.provider {
            Provider::OpenAiCompatible => self.call_openai(request),
            Provider::Gemini => self.call_gemini(request),
        }
    }

    fn call_openai(&self, request: &LlmRequest) -> Result<RawCompletion, LlmError> {
        let body = build_openai_payload(&self.config.model, request)?;

        let resp = self
            .agent
            .post(&self.config.api_url)
            .set("Authorization", &format!("Bearer {}", self.config.api_key))
            .set("Content-Type", "application/json")
            .send_json(body)
            .map_err(|e| {
                LlmError(format!(
                    "OpenAI-compatible request failed: {}",
                    sanitize_ureq_err(e, &self.config.api_key)
                ))
            })?;

        let json: Value = resp
            .into_json()
            .map_err(|e| LlmError(format!("invalid JSON response from provider: {}", e)))?;

        parse_openai_response(&json)
    }

    fn call_gemini(&self, request: &LlmRequest) -> Result<RawCompletion, LlmError> {
        let user_content = serde_json::to_string_pretty(&json!({
            "app_name": request.app_name,
            "step": request.step,
            "max_steps": request.max_steps,
            "tools": request.tools,
            "observations": request.observations,
        }))
        .map_err(|e| LlmError(format!("failed to serialize request: {}", e)))?;

        let body = json!({
            "system_instruction": {
                "parts": [{ "text": request.system_instructions }]
            },
            "contents": [
                {
                    "role": "user",
                    "parts": [{ "text": user_content }]
                }
            ],
            "generationConfig": {
                "temperature": 0.0,
                "responseMimeType": "application/json"
            }
        });

        let resp = self
            .agent
            .post(&self.config.api_url)
            .set("x-goog-api-key", &self.config.api_key)
            .set("Content-Type", "application/json")
            .send_json(body)
            .map_err(|e| {
                LlmError(format!(
                    "Gemini request failed: {}",
                    sanitize_ureq_err(e, &self.config.api_key)
                ))
            })?;

        let json: Value = resp
            .into_json()
            .map_err(|e| LlmError(format!("invalid JSON response from Gemini: {}", e)))?;

        parse_gemini_response(&json)
    }
}

impl LlmClient for HttpLlmClient {
    fn name(&self) -> &str {
        match self.config.provider {
            Provider::OpenAiCompatible => "HttpLlmClient (OpenAI-compatible)",
            Provider::Gemini => "HttpLlmClient (Gemini)",
        }
    }

    fn decide(&self, request: &LlmRequest) -> Result<LlmDecision, LlmError> {
        let raw = self.complete_raw(request)?;
        let cleaned = strip_markdown_fences(&raw.text);
        serde_json::from_str::<LlmDecision>(cleaned).map_err(|e| {
            LlmError(format!(
                "failed to parse LLM decision JSON ({}): {}",
                e, cleaned
            ))
        })
    }
}

pub fn parse_openai_response(json: &Value) -> Result<RawCompletion, LlmError> {
    let text = json
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| LlmError("response missing choices[0].message.content".into()))?;

    let finish_reason = json
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
        .map(str::to_string);

    let usage = UsageStats {
        prompt_tokens: json
            .pointer("/usage/prompt_tokens")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok()),
        completion_tokens: json
            .pointer("/usage/completion_tokens")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok()),
        reasoning_tokens: json
            .pointer("/usage/completion_tokens_details/reasoning_tokens")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok()),
        finish_reason,
    };

    Ok(RawCompletion { text, usage })
}

pub fn parse_gemini_response(json: &Value) -> Result<RawCompletion, LlmError> {
    let text = json
        .pointer("/candidates/0/content/parts/0/text")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| {
            LlmError("response missing candidates[0].content.parts[0].text".into())
        })?;

    let finish_reason = json
        .pointer("/candidates/0/finishReason")
        .and_then(Value::as_str)
        .map(str::to_string);

    let usage = UsageStats {
        prompt_tokens: json
            .pointer("/usageMetadata/promptTokenCount")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok()),
        completion_tokens: json
            .pointer("/usageMetadata/candidatesTokenCount")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok()),
        reasoning_tokens: json
            .pointer("/usageMetadata/thoughtsTokenCount")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok()),
        finish_reason,
    };

    Ok(RawCompletion { text, usage })
}

pub fn scrub_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        text.to_string()
    } else {
        text.replace(secret, "[REDACTED_SECRET]")
    }
}

impl HttpLlmConfig {
    pub fn scrub_error(&self, text: &str) -> String {
        scrub_secret(text, &self.api_key)
    }

    #[cfg(test)]
    pub fn for_test(provider: Provider, api_url: &str, model: &str, api_key: &str) -> Self {
        Self {
            provider,
            api_url: api_url.to_string(),
            model: model.to_string(),
            api_key: api_key.to_string(),
        }
    }
}

pub fn default_system_instructions() -> String {
    r#"You are an embeddable desktop troubleshooting assistant.
All PII and secrets in observations have been replaced with placeholders like <USER_1>, <HOST_1>, <IP_1>, <EMAIL_1>, <SID_1>, <MAC_1>, <SERIAL_1>, and [REDACTED_SECRET].
Only use tools defined in the provided manifest. Never invent tool names.
You MUST respond with valid JSON only (no markdown fences, no extra prose) — EXACTLY ONE JSON object matching one of these shapes:
1. {"decision":"call_tool","tool_name":"...","arguments":{},"reasoning":"..."}  (read_only tools only)
2. {"decision":"propose_fix","tool_name":"...","arguments":{},"what_found":"...","what_to_do":"...","expected_outcome":"..."}  (write_action tools only)
3. {"decision":"done","summary":"..."}
4. {"decision":"escalate","reason":"..."}
"#.to_string()
}

fn build_openai_payload(model: &str, request: &LlmRequest) -> Result<Value, LlmError> {
    let user_content = serde_json::to_string_pretty(&json!({
        "app_name": request.app_name,
        "step": request.step,
        "max_steps": request.max_steps,
        "tools": request.tools,
        "observations": request.observations,
    }))
    .map_err(|e| LlmError(format!("failed to serialize request: {}", e)))?;

    // Providers like Groq reject response_format={"type":"json_object"} unless the prompt mentions JSON.
    let system_prompt = if request.system_instructions.to_ascii_lowercase().contains("json") {
        request.system_instructions.clone()
    } else {
        format!(
            "{}\nReturn a single valid JSON object only.",
            request.system_instructions
        )
    };

    Ok(json!({
        "model": model,
        "temperature": 0.0,
        "response_format": { "type": "json_object" },
        "messages": [
            { "role": "system", "content": system_prompt },
            { "role": "user", "content": user_content }
        ]
    }))
}

pub fn strip_markdown_fences(s: &str) -> &str {
    let trimmed = s.trim();
    if let Some(rest) = trimmed.strip_prefix("```json") {
        if let Some(inner) = rest.strip_suffix("```") {
            return inner.trim();
        }
    }
    if let Some(rest) = trimmed.strip_prefix("```") {
        if let Some(inner) = rest.strip_suffix("```") {
            return inner.trim();
        }
    }
    trimmed
}

fn sanitize_ureq_err(err: ureq::Error, api_key: &str) -> String {
    match err {
        ureq::Error::Status(code, resp) => {
            let status_text = resp.status_text().to_string();
            let raw_body = resp.into_string().unwrap_or_default();
            format_http_error(code, &status_text, &raw_body, api_key)
        }
        ureq::Error::Transport(t) => {
            let msg = t.to_string();
            let scrubbed = if api_key.is_empty() {
                msg
            } else {
                msg.replace(api_key, "[REDACTED_SECRET]")
            };
            format!("transport error: {}", scrubbed)
        }
    }
}

fn format_http_error(code: u16, status_text: &str, raw_body: &str, api_key: &str) -> String {
    let trimmed = raw_body.trim();
    let scrubbed = if api_key.is_empty() {
        trimmed.to_string()
    } else {
        trimmed.replace(api_key, "[REDACTED_SECRET]")
    };

    if scrubbed.is_empty() {
        return format!("HTTP {} {}", code, status_text);
    }

    let truncated = truncate_chars(&scrubbed, 1024);

    if let Ok(parsed) = serde_json::from_str::<Value>(&scrubbed) {
        if let Some(err_msg) = parsed.pointer("/error/message").and_then(Value::as_str) {
            return format!(
                "HTTP {} {} - {} | body: {}",
                code, status_text, err_msg, truncated
            );
        }
    }

    format!("HTTP {} {} | body: {}", code, status_text, truncated)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}... (truncated)", taken)
    } else {
        taken
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_error_includes_error_message_and_body() {
        let body = r#"{"error":{"message":"The model `foo` does not exist","type":"invalid_request_error","code":"model_not_found"}}"#;
        let msg = format_http_error(400, "Bad Request", body, "gsk_super_secret");
        assert!(msg.contains("HTTP 400 Bad Request"));
        assert!(msg.contains("The model `foo` does not exist"));
        assert!(msg.contains(body));
    }

    #[test]
    fn http_error_redacts_echoed_api_key() {
        let body = r#"{"error":{"message":"Invalid key gsk_super_secret"}}"#;
        let msg = format_http_error(401, "Unauthorized", body, "gsk_super_secret");
        assert!(!msg.contains("gsk_super_secret"));
        assert!(msg.contains("[REDACTED_SECRET]"));
    }

    #[test]
    fn http_error_handles_empty_and_plain_text_bodies() {
        assert_eq!(
            format_http_error(500, "Internal Server Error", "   ", ""),
            "HTTP 500 Internal Server Error"
        );
        assert_eq!(
            format_http_error(502, "Bad Gateway", "upstream down", ""),
            "HTTP 502 Bad Gateway | body: upstream down"
        );
    }

    #[test]
    fn openai_payload_is_groq_compatible_and_mentions_json() {
        let req = LlmRequest {
            app_name: "Laptop Power Switcher".into(),
            step: 1,
            max_steps: 5,
            system_instructions: "Be helpful.".into(),
            tools: vec![],
            observations: vec![],
        };
        let payload = build_openai_payload("llama-3.3-70b-versatile", &req).unwrap();
        let obj = payload.as_object().unwrap();
        assert_eq!(obj.len(), 4);
        assert!(obj.contains_key("model"));
        assert!(obj.contains_key("temperature"));
        assert!(obj.contains_key("response_format"));
        assert!(obj.contains_key("messages"));

        let sys = payload["messages"][0]["content"].as_str().unwrap();
        assert!(sys.to_ascii_lowercase().contains("valid json"));

        let user = payload["messages"][1]["content"].as_str().unwrap();
        assert!(!user.contains("system_instructions"));
    }
}
