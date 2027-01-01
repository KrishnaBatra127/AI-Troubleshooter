use crate::manifest::ToolSpec;
use crate::redactor::Redactor;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::env;
use std::fmt;
use std::fs;
use std::path::Path;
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

/// Load optional `.env` key=value pairs from the current working directory without
/// overwriting environment variables that are already set in the process environment.
/// Never logs or prints file contents or values.
pub fn load_dotenv() {
    load_dotenv_from_path(Path::new(".env"));
}

fn load_dotenv_from_path(path: &Path) {
    let Ok(content) = fs::read_to_string(path) else {
        return;
    };
    for (key, value) in parse_dotenv(&content) {
        if env::var_os(&key).is_none() {
            env::set_var(&key, &value);
        }
    }
}

fn parse_dotenv(content: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        if key.is_empty() || key.chars().any(char::is_whitespace) {
            continue;
        }
        let val = strip_surrounding_quotes(raw_val.trim());
        pairs.push((key.to_string(), val.to_string()));
    }
    pairs
}

fn strip_surrounding_quotes(s: &str) -> &str {
    if s.len() >= 2 {
        if let Some(inner) = s.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
            return inner;
        }
        if let Some(inner) = s.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
            return inner;
        }
    }
    s
}

impl HttpLlmConfig {
    /// Load configuration purely from environment variables (no hardcoded keys).
    ///
    /// Env vars:
    /// - `TROUBLESHOOTER_PROVIDER`: `groq`, `openai` (default), `ollama`, or `gemini`
    /// - `TROUBLESHOOTER_API_KEY` (or provider fallback: `GROQ_API_KEY` / `OPENAI_API_KEY` / `GEMINI_API_KEY`)
    /// - `TROUBLESHOOTER_MODEL` (optional override over provider preset)
    /// - `TROUBLESHOOTER_API_URL` (optional override over provider preset)
    pub fn from_env() -> Result<Self, LlmError> {
        Self::from_lookup(|key| env::var(key).ok())
    }

    fn from_lookup<F>(get_var: F) -> Result<Self, LlmError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let non_empty = |key: &str| get_var(key).filter(|v| !v.trim().is_empty());

        let provider_raw = non_empty("TROUBLESHOOTER_PROVIDER")
            .unwrap_or_else(|| "openai".to_string())
            .to_ascii_lowercase();

        let (provider, default_model, default_url, api_key) = match provider_raw.as_str() {
            "groq" => {
                let key = non_empty("GROQ_API_KEY")
                    .or_else(|| non_empty("TROUBLESHOOTER_API_KEY"))
                    .or_else(|| non_empty("OPENAI_API_KEY"))
                    .ok_or_else(|| {
                        LlmError(
                            "missing API key: set GROQ_API_KEY, TROUBLESHOOTER_API_KEY, or OPENAI_API_KEY (or run with --mock)".into(),
                        )
                    })?;
                (
                    Provider::OpenAiCompatible,
                    "openai/gpt-oss-120b".to_string(),
                    "https://api.groq.com/openai/v1/chat/completions".to_string(),
                    key,
                )
            }
            "openai" | "openai-compatible" | "openai_compatible" => {
                let key = non_empty("TROUBLESHOOTER_API_KEY")
                    .or_else(|| non_empty("OPENAI_API_KEY"))
                    .ok_or_else(|| {
                        LlmError(
                            "missing API key: set TROUBLESHOOTER_API_KEY or OPENAI_API_KEY (or run with --mock)".into(),
                        )
                    })?;
                (
                    Provider::OpenAiCompatible,
                    "gpt-4o-mini".to_string(),
                    "https://api.openai.com/v1/chat/completions".to_string(),
                    key,
                )
            }
            "ollama" => {
                let key = non_empty("TROUBLESHOOTER_API_KEY")
                    .or_else(|| non_empty("OPENAI_API_KEY"))
                    .unwrap_or_default();
                (
                    Provider::OpenAiCompatible,
                    "llama3.2".to_string(),
                    "http://localhost:11434/v1/chat/completions".to_string(),
                    key,
                )
            }
            "gemini" => {
                let key = non_empty("TROUBLESHOOTER_API_KEY")
                    .or_else(|| non_empty("GEMINI_API_KEY"))
                    .ok_or_else(|| {
                        LlmError(
                            "missing API key: set TROUBLESHOOTER_API_KEY or GEMINI_API_KEY (or run with --mock)".into(),
                        )
                    })?;
                let model = non_empty("TROUBLESHOOTER_MODEL")
                    .unwrap_or_else(|| "gemini-2.5-flash".to_string());
                let url = format!(
                    "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
                    model
                );
                (Provider::Gemini, model, url, key)
            }
            other => {
                return Err(LlmError(format!(
                    "unsupported TROUBLESHOOTER_PROVIDER '{}' (expected 'groq', 'openai', 'ollama', or 'gemini')",
                    other
                )));
            }
        };

        let model = non_empty("TROUBLESHOOTER_MODEL").unwrap_or(default_model);
        let api_url = non_empty("TROUBLESHOOTER_API_URL").unwrap_or(default_url);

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

        let mut req = self
            .agent
            .post(&self.config.api_url)
            .set("Content-Type", "application/json");
        if !self.config.api_key.is_empty() {
            req = req.set("Authorization", &format!("Bearer {}", self.config.api_key));
        }
        let resp = req.send_json(body).map_err(|e| {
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

/// Structured read-only diagnosis returned by `live_diagnose` (CLI and MCP).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosisReport {
    pub confidence: String,
    pub summary: String,
    pub likely_root_causes: Vec<String>,
    pub safe_next_checks: Vec<String>,
    pub user_recommendations: Vec<String>,
}

/// Extracts and parses a `DiagnosisReport` JSON object from raw LLM text.
///
/// Automatically trims whitespace, strips wrapping markdown code fences
/// (```` ```json ... ``` ```` / ```` ``` ... ``` ````), and extracts a JSON object
/// wrapped in leading/trailing prose. On failure, returns a clear fallback error
/// with a safely redacted, truncated preview (never panics or leaks raw secrets).
pub fn parse_diagnosis_response(raw: &str) -> Result<DiagnosisReport, String> {
    let candidate = extract_json_object(raw);
    serde_json::from_str::<DiagnosisReport>(candidate).map_err(|e| {
        let mut redactor = Redactor::new();
        let (safe_text, _) = redactor.redact_str(raw.trim());
        let preview = truncate_chars(&safe_text, 200);
        format!(
            "Model returned non-JSON or truncated diagnosis output ({}). Check TROUBLESHOOTER_MODEL or increase max tokens. Preview (first 200 chars): \"{}\"",
            e, preview
        )
    })
}

fn extract_json_object(raw: &str) -> &str {
    let trimmed = raw.trim();
    let unfenced = strip_markdown_fences(trimmed).trim();

    if unfenced.starts_with('{') && unfenced.ends_with('}') {
        return unfenced;
    }

    if let Some(start) = unfenced.find('{') {
        let slice = &unfenced[start..];
        let mut depth: usize = 0;
        let mut in_string = false;
        let mut escape = false;

        for (idx, ch) in slice.char_indices() {
            if in_string {
                if escape {
                    escape = false;
                } else if ch == '\\' {
                    escape = true;
                } else if ch == '"' {
                    in_string = false;
                }
                continue;
            }

            match ch {
                '"' => in_string = true,
                '{' => depth += 1,
                '}' => {
                    if depth > 0 {
                        depth -= 1;
                        if depth == 0 {
                            return &slice[..=idx];
                        }
                    }
                }
                _ => {}
            }
        }

        if let Some(last_close) = slice.rfind('}') {
            if last_close > 0 {
                return &slice[..=last_close];
            }
        }
    }

    unfenced
}

pub fn strip_markdown_fences(s: &str) -> &str {
    let trimmed = s.trim();
    if let Some(rest) = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```JSON"))
    {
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

    #[test]
    fn dotenv_parser_skips_comments_blanks_and_strips_quotes() {
        let sample = r#"
        # comment line

        GROQ_API_KEY = "gsk_quoted_123"
        OPENAI_API_KEY='sk_single_456'
        TROUBLESHOOTER_PROVIDER=groq
        INVALID LINE WITHOUT EQUALS
        EMPTY_KEY =
        "#;
        let parsed = parse_dotenv(sample);
        assert_eq!(
            parsed,
            vec![
                ("GROQ_API_KEY".to_string(), "gsk_quoted_123".to_string()),
                ("OPENAI_API_KEY".to_string(), "sk_single_456".to_string()),
                ("TROUBLESHOOTER_PROVIDER".to_string(), "groq".to_string()),
                ("EMPTY_KEY".to_string(), "".to_string()),
            ]
        );
    }

    #[test]
    fn dotenv_does_not_overwrite_existing_env_var() {
        let existing_key = "AI_TROUBLESHOOTER_TEST_DOTENV_EXISTING";
        let fresh_key = "AI_TROUBLESHOOTER_TEST_DOTENV_FRESH";
        env::set_var(existing_key, "from_process");
        env::remove_var(fresh_key);

        let temp_path = env::temp_dir().join("ai_troubleshooter_dotenv_test.env");
        fs::write(
            &temp_path,
            format!(
                "# sample\n{} = \"from_file\"\n{} = 'loaded_value'\n",
                existing_key, fresh_key
            ),
        )
        .unwrap();

        load_dotenv_from_path(&temp_path);

        assert_eq!(env::var(existing_key).ok().as_deref(), Some("from_process"));
        assert_eq!(env::var(fresh_key).ok().as_deref(), Some("loaded_value"));

        env::remove_var(existing_key);
        env::remove_var(fresh_key);
        let _ = fs::remove_file(&temp_path);
    }

    #[test]
    fn provider_presets_and_overrides_work() {
        let map_lookup = |pairs: &[(&str, &str)]| {
            let owned: Vec<(String, String)> = pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            move |key: &str| {
                owned
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v.clone())
            }
        };

        // Groq preset + key precedence (GROQ_API_KEY -> TROUBLESHOOTER_API_KEY -> OPENAI_API_KEY)
        let groq = HttpLlmConfig::from_lookup(map_lookup(&[
            ("TROUBLESHOOTER_PROVIDER", "groq"),
            ("GROQ_API_KEY", "gsk_first"),
            ("TROUBLESHOOTER_API_KEY", "ts_second"),
            ("OPENAI_API_KEY", "oai_third"),
        ]))
        .unwrap();
        assert_eq!(groq.provider, Provider::OpenAiCompatible);
        assert_eq!(groq.api_url, "https://api.groq.com/openai/v1/chat/completions");
        assert_eq!(groq.model, "openai/gpt-oss-120b");
        assert_eq!(groq.api_key, "gsk_first");

        // Explicit overrides take precedence over preset defaults.
        let groq_override = HttpLlmConfig::from_lookup(map_lookup(&[
            ("TROUBLESHOOTER_PROVIDER", "groq"),
            ("OPENAI_API_KEY", "oai_fallback"),
            ("TROUBLESHOOTER_MODEL", "llama-3.3-70b-versatile"),
            ("TROUBLESHOOTER_API_URL", "https://proxy.example.com/v1/chat/completions"),
        ]))
        .unwrap();
        assert_eq!(groq_override.api_key, "oai_fallback");
        assert_eq!(groq_override.model, "llama-3.3-70b-versatile");
        assert_eq!(
            groq_override.api_url,
            "https://proxy.example.com/v1/chat/completions"
        );

        // OpenAI default preset
        let openai = HttpLlmConfig::from_lookup(map_lookup(&[("OPENAI_API_KEY", "sk_test")]))
            .unwrap();
        assert_eq!(openai.provider, Provider::OpenAiCompatible);
        assert_eq!(openai.api_url, "https://api.openai.com/v1/chat/completions");
        assert_eq!(openai.model, "gpt-4o-mini");

        // Ollama local preset requires no API key
        let ollama =
            HttpLlmConfig::from_lookup(map_lookup(&[("TROUBLESHOOTER_PROVIDER", "ollama")]))
                .unwrap();
        assert_eq!(ollama.provider, Provider::OpenAiCompatible);
        assert_eq!(ollama.api_url, "http://localhost:11434/v1/chat/completions");
        assert_eq!(ollama.model, "llama3.2");
        assert!(ollama.api_key.is_empty());

        // Gemini preset unchanged
        let gemini = HttpLlmConfig::from_lookup(map_lookup(&[
            ("TROUBLESHOOTER_PROVIDER", "gemini"),
            ("GEMINI_API_KEY", "AIza_test"),
        ]))
        .unwrap();
        assert_eq!(gemini.provider, Provider::Gemini);
        assert_eq!(gemini.model, "gemini-2.5-flash");
        assert_eq!(
            gemini.api_url,
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent"
        );
    }

    #[test]
    fn diagnosis_parser_accepts_valid_raw_json() {
        let raw = r#"{"confidence":"high","summary":"All nominal.","likely_root_causes":[],"safe_next_checks":["Check display Hz"],"user_recommendations":["No action needed"]}"#;
        let report = parse_diagnosis_response(raw).expect("valid raw JSON should parse");
        assert_eq!(report.confidence, "high");
        assert_eq!(report.summary, "All nominal.");
        assert!(report.likely_root_causes.is_empty());
        assert_eq!(report.safe_next_checks, vec!["Check display Hz"]);
        assert_eq!(report.user_recommendations, vec!["No action needed"]);
    }

    #[test]
    fn diagnosis_parser_strips_markdown_json_fences() {
        let raw = "  ```json\n{\n  \"confidence\": \"medium\",\n  \"summary\": \"Vendor service active.\",\n  \"likely_root_causes\": [\"ArmouryCrate running\"],\n  \"safe_next_checks\": [\"Check Events\"],\n  \"user_recommendations\": [\"Review power plan\"]\n}\n```  ";
        let report = parse_diagnosis_response(raw).expect("fenced JSON should parse");
        assert_eq!(report.confidence, "medium");
        assert_eq!(report.likely_root_causes, vec!["ArmouryCrate running"]);
    }

    #[test]
    fn diagnosis_parser_extracts_json_from_surrounding_prose() {
        let raw = "Here is my analysis:\n{\"confidence\":\"low\",\"summary\":\"Unclear.\",\"likely_root_causes\":[\"Insufficient data\"],\"safe_next_checks\":[\"Run again on battery\"],\"user_recommendations\":[\"Monitor refresh rate\"]}\nHope this helps! {note}";
        let report = parse_diagnosis_response(raw).expect("prose-wrapped JSON should parse");
        assert_eq!(report.confidence, "low");
        assert_eq!(report.summary, "Unclear.");
    }

    #[test]
    fn diagnosis_parser_returns_fallback_error_on_truncated_or_non_json() {
        let secret = "GROQ_KEY=gsk_leak_test_999";
        let truncated = format!(
            "{{\"confidence\":\"high\",\"summary\":\"Cut off {} {}",
            secret,
            "x".repeat(300)
        );
        let err = parse_diagnosis_response(&truncated).expect_err("truncated JSON must fail");
        assert!(err.contains("non-JSON or truncated"));
        assert!(err.contains("TROUBLESHOOTER_MODEL"));
        assert!(err.contains("max tokens"));
        assert!(err.contains("truncated"));
        assert!(!err.contains("gsk_leak_test_999"));
        assert!(err.contains("[REDACTED_SECRET]"));

        let prose_only = "Sorry, I cannot diagnose that without more logs.";
        let err2 = parse_diagnosis_response(prose_only).expect_err("plain prose must fail");
        assert!(err2.contains("non-JSON or truncated"));
        assert!(err2.contains("Sorry, I cannot diagnose"));

        let missing_field = r#"{"confidence":"high","summary":"Missing arrays"}"#;
        let err3 =
            parse_diagnosis_response(missing_field).expect_err("missing required fields must fail");
        assert!(err3.contains("non-JSON or truncated"));
        assert!(err3.contains("missing field"));
    }
}
