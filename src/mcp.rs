use crate::llm::{
    strip_markdown_fences, HttpLlmClient, HttpLlmConfig, LlmClient, LlmDecision, LlmRequest,
    MockLlmClient, Observation,
};
use crate::manifest::{Manifest, ToolSpec, ToolType, UndoStrategy};
use crate::mock_tools::MockEnvironment;
use crate::model_probe;
use crate::redactor::{RedactionSummary, Redactor};
use crate::state_machine::{
    unix_timestamp, write_and_flush_backup, ActionSignature, ApprovalCard, ApprovalDecision,
    BackupState, Harness, HarnessUi, PostVerifyDecision, State, VerificationReport,
};
use crate::windows_probe;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

const PROTOCOL_VERSION_DEFAULT: &str = "2024-11-05";
const SERVER_NAME: &str = "ai-troubleshooter-sidecar";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

const ERR_PARSE: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;

struct PendingApproval {
    step: usize,
    tool: ToolSpec,
    arguments: Value,
    signature: ActionSignature,
}

struct PausedSession {
    session_id: String,
    harness: Harness,
    llm: Box<dyn LlmClient>,
    step: usize,
    backup_written: bool,
    pending: PendingApproval,
}

/// Logs all harness telemetry exclusively to `stderr` so `stdout` stays pure JSON-RPC 2.0.
struct StderrUi;

impl HarnessUi for StderrUi {
    fn on_state_change(&mut self, state: State, detail: &str) {
        eprintln!("[mcp:{}] {}", state, detail);
    }

    fn on_redaction(&mut self, stage: &str, summary: &RedactionSummary) {
        eprintln!("[mcp:privacy] ({}): {}", stage, summary.format_summary());
    }

    fn maybe_preview_payload(&mut self, _request: &LlmRequest) {}

    fn request_approval(&mut self, _card: &ApprovalCard) -> ApprovalDecision {
        // MCP pauses instead of blocking stdin.
        ApprovalDecision::Skip
    }

    fn on_backup_written(&mut self, path: &Path) {
        eprintln!("[mcp:backup] flushed to {}", path.display());
    }

    fn on_verifying_start(&mut self, sensor_tool: &str, delay_seconds: u64) {
        eprintln!(
            "[mcp:verify] waiting {}s before running '{}'",
            delay_seconds, sensor_tool
        );
    }

    fn on_verification_result(&mut self, report: &VerificationReport) {
        eprintln!(
            "[mcp:verify] fix_stuck={} sensor={} delay={}s: {}",
            report.fix_stuck, report.sensor_tool, report.delay_seconds, report.detail
        );
    }

    fn request_post_verify_action(&mut self, _report: &VerificationReport) -> PostVerifyDecision {
        PostVerifyDecision::Continue
    }

    fn on_info(&mut self, message: &str) {
        eprintln!("[mcp] {}", message);
    }
}

pub struct McpServer {
    manifest: Manifest,
    backup_path: PathBuf,
    model_cache_path: PathBuf,
    default_mock: bool,
    default_mock_revert: bool,
    skip_sleep: bool,
    next_session_num: u64,
    sessions: HashMap<String, PausedSession>,
}

impl McpServer {
    pub fn new(
        manifest: Manifest,
        backup_path: PathBuf,
        model_cache_path: PathBuf,
        default_mock: bool,
        default_mock_revert: bool,
    ) -> Self {
        Self {
            manifest,
            backup_path,
            model_cache_path,
            default_mock,
            default_mock_revert,
            skip_sleep: false,
            next_session_num: 1,
            sessions: HashMap::new(),
        }
    }

    /// Runs the synchronous newline-delimited JSON-RPC 2.0 loop.
    pub fn serve<R: BufRead, W: Write>(&mut self, reader: R, writer: &mut W) -> io::Result<()> {
        for line in reader.lines() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(response) = self.handle_line(trimmed) {
                let encoded = serde_json::to_string(&response)
                    .unwrap_or_else(|_| r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"Internal serialization error"}}"#.to_string());
                writeln!(writer, "{}", encoded)?;
                writer.flush()?;
            }
        }
        Ok(())
    }

    /// Processes a single JSON-RPC 2.0 line. Returns `None` for notifications (no `id`).
    pub fn handle_line(&mut self, line: &str) -> Option<Value> {
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[mcp:error] parse error: {}", e);
                return Some(jsonrpc_error(
                    Value::Null,
                    ERR_PARSE,
                    format!("Parse error: {}", e),
                ));
            }
        };

        let Some(obj) = msg.as_object() else {
            return Some(jsonrpc_error(
                Value::Null,
                ERR_INVALID_REQUEST,
                "Invalid Request: expected JSON object".to_string(),
            ));
        };

        let id = obj.get("id").cloned();
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            // Notifications without id or malformed request objects.
            if id.is_none() {
                return None;
            }
            return Some(jsonrpc_error(
                id.unwrap_or(Value::Null),
                ERR_INVALID_REQUEST,
                "Invalid Request: missing string 'method'".to_string(),
            ));
        };

        // Notifications have no `id` and MUST NOT emit a response on stdout.
        let Some(req_id) = id else {
            eprintln!("[mcp:notification] {}", method);
            return None;
        };

        let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

        let response = match method {
            "initialize" => self.handle_initialize(req_id, &params),
            "tools/list" => self.handle_tools_list(req_id),
            "tools/call" => self.handle_tools_call(req_id, &params),
            other => jsonrpc_error(
                req_id,
                ERR_METHOD_NOT_FOUND,
                format!("Method not found: {}", other),
            ),
        };

        Some(response)
    }

    fn handle_initialize(&self, id: Value, params: &Value) -> Value {
        let protocol_version = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(PROTOCOL_VERSION_DEFAULT);

        jsonrpc_result(
            id,
            json!({
                "protocolVersion": protocol_version,
                "serverInfo": {
                    "name": SERVER_NAME,
                    "version": SERVER_VERSION
                },
                "capabilities": {
                    "tools": {}
                }
            }),
        )
    }

    fn handle_tools_list(&self, id: Value) -> Value {
        let mut tools: Vec<Value> = self
            .manifest
            .tools
            .iter()
            .map(|t| {
                let schema = t
                    .input_schema
                    .clone()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                json!({
                    "name": t.name,
                    "description": t.description,
                    "inputSchema": schema
                })
            })
            .collect();

        tools.push(json!({
            "name": "troubleshoot_start",
            "description": "Starts a bounded 5-step troubleshooting session and returns done, escalated, or awaiting_approval (with session_id and approval_card).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mock": {
                        "type": "boolean",
                        "description": "Use offline MockLlmClient instead of cloud HTTP API."
                    },
                    "mock_revert": {
                        "type": "boolean",
                        "description": "Simulate OEM reverting refresh rate during verification (implies mock)."
                    }
                },
                "additionalProperties": false
            }
        }));

        tools.push(json!({
            "name": "troubleshoot_respond",
            "description": "Resumes a paused troubleshooting session after user review of an approval card.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Session ID returned by troubleshoot_start."
                    },
                    "decision": {
                        "type": "string",
                        "enum": ["approve", "skip", "cancel", "undo"],
                        "description": "User decision for the pending action."
                    }
                },
                "required": ["session_id", "decision"],
                "additionalProperties": false
            }
        }));

        tools.push(json!({
            "name": "probe_model",
            "description": "Runs or returns the cached one-time synthetic model probe (model_profile.json) without exposing the API key.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "force_retest": {
                        "type": "boolean",
                        "description": "Force a fresh probe instead of using cached model_profile.json."
                    }
                },
                "additionalProperties": false
            }
        }));

        tools.push(json!({
            "name": "live_diagnose",
            "description": "Runs the real non-Admin Windows power probe, redacts sensitive data, and returns a strictly read-only AI diagnosis (no write actions, no approval prompt, backup_state.json untouched).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mock": {
                        "type": "boolean",
                        "description": "Use a synthetic offline read-only diagnosis instead of calling a cloud LLM."
                    }
                },
                "additionalProperties": false
            }
        }));

        jsonrpc_result(id, json!({ "tools": tools }))
    }

    fn handle_tools_call(&mut self, id: Value, params: &Value) -> Value {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                "Invalid params: 'name' string is required".to_string(),
            );
        };

        let arguments = match params.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(v) if v.is_object() => v.clone(),
            Some(_) => {
                return jsonrpc_error(
                    id,
                    ERR_INVALID_PARAMS,
                    "Invalid params: 'arguments' must be an object".to_string(),
                );
            }
        };

        match name {
            "get_power_environment" => self.call_get_power_environment(id),
            "live_diagnose" => self.call_live_diagnose(id, &arguments),
            "troubleshoot_start" => self.call_troubleshoot_start(id, &arguments),
            "troubleshoot_respond" => self.call_troubleshoot_respond(id, &arguments),
            "probe_model" => self.call_probe_model(id, &arguments),
            other => jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                format!("Unknown tool: {}", other),
            ),
        }
    }

    fn call_get_power_environment(&self, id: Value) -> Value {
        match windows_probe::run_get_power_environment() {
            Ok(raw) => {
                let mut redactor = Redactor::new();
                let (sanitized, summary) = redactor.redact_json(&raw);
                eprintln!(
                    "[mcp:privacy] (get_power_environment): {}",
                    summary.format_summary()
                );
                mcp_text_result(id, &sanitized, false)
            }
            Err(err) => {
                eprintln!("[mcp:error] get_power_environment failed: {}", err);
                mcp_raw_text_result(id, err, true)
            }
        }
    }

    fn call_live_diagnose(&self, id: Value, arguments: &Value) -> Value {
        let use_mock = arguments
            .get("mock")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let raw = match windows_probe::run_get_power_environment() {
            Ok(data) => data,
            Err(err) => {
                eprintln!("[mcp:error] live_diagnose probe failed: {}", err);
                return mcp_raw_text_result(id, err, true);
            }
        };

        match execute_live_diagnose(&raw, use_mock) {
            Ok((diagnosis, _request)) => mcp_text_result(id, &diagnosis, false),
            Err(err) => {
                eprintln!("[mcp:error] live_diagnose failed: {}", err);
                mcp_raw_text_result(id, err, true)
            }
        }
    }

    fn call_probe_model(&self, id: Value, arguments: &Value) -> Value {
        let force_retest = arguments
            .get("force_retest")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let config = match HttpLlmConfig::from_env() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[mcp:error] probe_model config error: {}", e);
                return mcp_raw_text_result(id, e.to_string(), true);
            }
        };

        let profile =
            model_probe::load_or_run_probe(&config, &self.model_cache_path, force_retest);
        let value = serde_json::to_value(&profile).unwrap_or_else(|_| json!({ "ok": false }));
        mcp_text_result(id, &value, !profile.ok)
    }

    fn call_troubleshoot_start(&mut self, id: Value, arguments: &Value) -> Value {
        let mock_revert = arguments
            .get("mock_revert")
            .and_then(Value::as_bool)
            .unwrap_or(self.default_mock_revert);
        let use_mock = arguments
            .get("mock")
            .and_then(Value::as_bool)
            .unwrap_or(self.default_mock || mock_revert);

        let llm: Box<dyn LlmClient> = if use_mock {
            Box::new(MockLlmClient::new(mock_revert))
        } else {
            match HttpLlmClient::from_env() {
                Ok(client) => Box::new(client),
                Err(e) => {
                    return mcp_raw_text_result(id, e.to_string(), true);
                }
            }
        };

        let env = MockEnvironment::default().with_oem_revert(mock_revert);
        let payload = self.start_session_with_llm(llm, env);
        mcp_text_result(id, &payload, false)
    }

    pub(crate) fn start_session_with_llm(
        &mut self,
        llm: Box<dyn LlmClient>,
        env: MockEnvironment,
    ) -> Value {
        let session_id = format!("sess_{}", self.next_session_num);
        self.next_session_num += 1;

        let mut harness = Harness::new(self.manifest.clone(), env, self.backup_path.clone());
        harness.skip_sleep = self.skip_sleep;
        let mut ui = StderrUi;

        // ── DISCOVERING ────────────────────────────────────────────────
        ui.on_state_change(State::Discovering, "Running initial read-only diagnostic sensor");
        if let Some(sensor) = harness.manifest.first_read_only_tool().cloned() {
            let raw = harness.env.execute(&sensor.name, &json!({}));
            let (sanitized, summary) = harness.redactor.redact_json(&raw.output);
            ui.on_redaction(&format!("tool output ({})", sensor.name), &summary);
            harness.last_snapshot = Some(sanitized.clone());
            harness.observations.push(Observation {
                step: 0,
                kind: "tool_result".into(),
                tool_name: Some(sensor.name),
                payload: sanitized,
            });
        } else {
            return json!({
                "status": "escalated",
                "session_id": session_id,
                "steps_used": 0,
                "reason": "No read_only tool available for discovery.",
                "backup_written": false
            });
        }

        self.advance_session(session_id, harness, llm, 0, false, None)
    }

    fn call_troubleshoot_respond(&mut self, id: Value, arguments: &Value) -> Value {
        let Some(session_id) = arguments.get("session_id").and_then(Value::as_str) else {
            return jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                "Invalid params: 'session_id' string is required".to_string(),
            );
        };
        let Some(decision_str) = arguments.get("decision").and_then(Value::as_str) else {
            return jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                "Invalid params: 'decision' string is required".to_string(),
            );
        };

        let decision = match decision_str.to_ascii_lowercase().as_str() {
            "approve" | "skip" | "cancel" | "undo" => decision_str.to_ascii_lowercase(),
            other => {
                return jsonrpc_error(
                    id,
                    ERR_INVALID_PARAMS,
                    format!(
                        "Invalid decision '{}' (expected approve, skip, cancel, or undo)",
                        other
                    ),
                );
            }
        };

        let Some(mut session) = self.sessions.remove(session_id) else {
            return jsonrpc_error(
                id,
                ERR_INVALID_PARAMS,
                format!("Unknown or completed session_id '{}'", session_id),
            );
        };

        let mut ui = StderrUi;
        let pending = session.pending;

        match decision.as_str() {
            "cancel" => {
                let msg = "Cancelled by user before applying any changes; environment untouched.";
                ui.on_state_change(State::Escalated, msg);
                mcp_text_result(
                    id,
                    &json!({
                        "status": "escalated",
                        "session_id": session.session_id,
                        "steps_used": session.step,
                        "reason": msg,
                        "backup_written": session.backup_written
                    }),
                    false,
                )
            }
            "undo" => {
                let msg = session.harness.perform_rollback(&mut ui);
                ui.on_state_change(State::RolledBack, &msg);
                mcp_text_result(
                    id,
                    &json!({
                        "status": "rolled_back",
                        "session_id": session.session_id,
                        "steps_used": session.step,
                        "message": msg,
                        "backup_written": session.backup_written
                    }),
                    false,
                )
            }
            "skip" => {
                ui.on_info(&format!(
                    "Skipped '{}'. No system changes made.",
                    pending.tool.name
                ));
                session.harness.observations.push(Observation {
                    step: pending.step,
                    kind: "action_skipped".into(),
                    tool_name: Some(pending.tool.name),
                    payload: json!({ "status": "skipped_by_user" }),
                });
                let payload = self.advance_session(
                    session.session_id,
                    session.harness,
                    session.llm,
                    session.step,
                    session.backup_written,
                    None,
                );
                mcp_text_result(id, &payload, false)
            }
            "approve" => {
                let before_hz = session
                    .harness
                    .last_snapshot
                    .as_ref()
                    .and_then(|v| v.get("current_refresh_rate_hz"))
                    .and_then(Value::as_u64);

                let undo_spec = pending.tool.undo.clone().unwrap();
                let backup = BackupState {
                    timestamp_unix: unix_timestamp(),
                    step: pending.step,
                    app_name: session.harness.manifest.app_name.clone(),
                    action_tool: pending.tool.name.clone(),
                    action_arguments: pending.arguments.clone(),
                    undo: undo_spec,
                    pre_action_snapshot: session.harness.last_snapshot.clone(),
                };
                if let Err(e) = write_and_flush_backup(&session.harness.backup_path, &backup) {
                    let msg = format!(
                        "Refusing to apply '{}': failed to write backup_state.json ({}).",
                        pending.tool.name, e
                    );
                    ui.on_state_change(State::Escalated, &msg);
                    return mcp_text_result(
                        id,
                        &json!({
                            "status": "escalated",
                            "session_id": session.session_id,
                            "steps_used": session.step,
                            "reason": msg,
                            "backup_written": session.backup_written
                        }),
                        false,
                    );
                }
                session.backup_written = true;
                ui.on_backup_written(&session.harness.backup_path);

                // ── APPLYING ───────────────────────────────────────────
                ui.on_state_change(
                    State::Applying,
                    &format!("Executing write_action '{}'", pending.tool.name),
                );
                let raw = session
                    .harness
                    .env
                    .execute(&pending.tool.name, &pending.arguments);
                let (sanitized, summary) = session.harness.redactor.redact_json(&raw.output);
                ui.on_redaction(&format!("tool output ({})", pending.tool.name), &summary);

                session.harness.observations.push(Observation {
                    step: pending.step,
                    kind: "action_result".into(),
                    tool_name: Some(pending.tool.name.clone()),
                    payload: json!({
                        "success": raw.success,
                        "output": sanitized
                    }),
                });

                let mut last_verification = None;
                if !raw.success {
                    session.harness.last_failed_action = Some(pending.signature);
                    ui.on_info(&format!(
                        "Action '{}' reported failure; duplicate-action blocker armed.",
                        pending.tool.name
                    ));
                } else {
                    session.harness.last_failed_action = None;
                    session.harness.last_applied_action =
                        Some((pending.tool.clone(), pending.arguments.clone()));

                    // ── VERIFYING ──────────────────────────────────────
                    let verify = pending.tool.verify_sensor.as_ref().unwrap();
                    ui.on_state_change(
                        State::Verifying,
                        &format!(
                            "Waiting {}s, then running sensor '{}'",
                            verify.delay_seconds, verify.tool_name
                        ),
                    );
                    ui.on_verifying_start(&verify.tool_name, verify.delay_seconds);
                    if !session.harness.skip_sleep && verify.delay_seconds > 0 {
                        thread::sleep(Duration::from_secs(verify.delay_seconds));
                    }
                    if let Some(revert_note) = session.harness.env.tick_verify_delay() {
                        ui.on_info(&revert_note);
                    }

                    let verify_raw = session.harness.env.execute(&verify.tool_name, &json!({}));
                    let (verify_sanitized, verify_summary) =
                        session.harness.redactor.redact_json(&verify_raw.output);
                    ui.on_redaction(
                        &format!("sensor output ({})", verify.tool_name),
                        &verify_summary,
                    );

                    let after_hz = verify_sanitized
                        .get("current_refresh_rate_hz")
                        .and_then(Value::as_u64);
                    let target_hz = verify_sanitized
                        .get("target_battery_refresh_hz")
                        .and_then(Value::as_u64);
                    let override_still_active = verify_sanitized
                        .get("refresh_rate_override_detected")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let vendor_service_status = verify_sanitized
                        .pointer("/vendor_services/0/status")
                        .and_then(Value::as_str)
                        .map(str::to_string);

                    let fix_stuck = !override_still_active
                        && match (after_hz, target_hz) {
                            (Some(a), Some(t)) => a == t,
                            _ => verify_raw.success,
                        };

                    let detail = if fix_stuck {
                        format!(
                            "Fix stuck: override cleared and refresh rate is now {}Hz.",
                            after_hz.unwrap_or(60)
                        )
                    } else {
                        let svc = vendor_service_status.as_deref().unwrap_or("Unknown");
                        format!(
                            "Fix did not stick: ArmouryCrateControlInterface is {} and refresh rate is {}Hz.",
                            svc,
                            after_hz.unwrap_or(165)
                        )
                    };

                    let report = VerificationReport {
                        sensor_tool: verify.tool_name.clone(),
                        delay_seconds: verify.delay_seconds,
                        fix_stuck,
                        before_refresh_hz: before_hz,
                        after_refresh_hz: after_hz,
                        detail: detail.clone(),
                    };
                    ui.on_verification_result(&report);

                    let verify_payload = json!({
                        "fix_stuck": fix_stuck,
                        "before_refresh_rate_hz": before_hz,
                        "current_refresh_rate_hz": after_hz,
                        "refresh_rate_override_detected": override_still_active,
                        "vendor_service_status": vendor_service_status,
                        "summary": detail
                    });
                    last_verification = Some(verify_payload.clone());
                    session.harness.last_snapshot = Some(verify_sanitized);
                    session.harness.observations.push(Observation {
                        step: pending.step,
                        kind: "verification_result".into(),
                        tool_name: Some(verify.tool_name.clone()),
                        payload: verify_payload,
                    });

                    if !fix_stuck {
                        session.harness.last_failed_action = Some(pending.signature);
                    }
                }

                let payload = self.advance_session(
                    session.session_id,
                    session.harness,
                    session.llm,
                    session.step,
                    session.backup_written,
                    last_verification,
                );
                mcp_text_result(id, &payload, false)
            }
            _ => unreachable!(),
        }
    }

    fn advance_session(
        &mut self,
        session_id: String,
        mut harness: Harness,
        llm: Box<dyn LlmClient>,
        mut step: usize,
        backup_written: bool,
        last_verification: Option<Value>,
    ) -> Value {
        let mut ui = StderrUi;
        loop {
            step += 1;
            if step > harness.max_steps {
                let msg = format!(
                    "Reached max_steps guard ({}). Stopping safely and escalating.",
                    harness.max_steps
                );
                ui.on_state_change(State::Escalated, &msg);
                return attach_verification(
                    json!({
                        "status": "escalated",
                        "session_id": session_id,
                        "steps_used": harness.max_steps,
                        "reason": msg,
                        "backup_written": backup_written
                    }),
                    last_verification,
                );
            }

            ui.on_state_change(
                State::Thinking,
                &format!("Step {}/{} — consulting {}", step, harness.max_steps, llm.name()),
            );
            let request = harness.build_sanitized_request(step, &mut ui);

            let decision = match llm.decide(&request) {
                Ok(d) => d,
                Err(e) => {
                    let msg = format!("LLM decision failed: {}", e);
                    ui.on_state_change(State::Escalated, &msg);
                    return attach_verification(
                        json!({
                            "status": "escalated",
                            "session_id": session_id,
                            "steps_used": step,
                            "reason": msg,
                            "backup_written": backup_written
                        }),
                        last_verification,
                    );
                }
            };

            match decision {
                LlmDecision::CallTool {
                    tool_name,
                    arguments,
                    reasoning,
                } => {
                    let Some(tool) = harness.manifest.get_tool(&tool_name).cloned() else {
                        let msg = format!("Blocked unknown tool '{}' proposed by model.", tool_name);
                        ui.on_state_change(State::Escalated, &msg);
                        return attach_verification(
                            json!({
                                "status": "escalated",
                                "session_id": session_id,
                                "steps_used": step,
                                "reason": msg,
                                "backup_written": backup_written
                            }),
                            last_verification,
                        );
                    };
                    if tool.tool_type != ToolType::ReadOnly {
                        let msg = format!(
                            "Blocked unapproved write_action '{}' inside call_tool.",
                            tool_name
                        );
                        ui.on_state_change(State::Escalated, &msg);
                        return attach_verification(
                            json!({
                                "status": "escalated",
                                "session_id": session_id,
                                "steps_used": step,
                                "reason": msg,
                                "backup_written": backup_written
                            }),
                            last_verification,
                        );
                    }
                    ui.on_info(&format!("Calling read-only tool '{}': {}", tool_name, reasoning));
                    let raw = harness.env.execute(&tool_name, &arguments);
                    let (sanitized, summary) = harness.redactor.redact_json(&raw.output);
                    ui.on_redaction(&format!("tool output ({})", tool_name), &summary);
                    harness.last_snapshot = Some(sanitized.clone());
                    harness.observations.push(Observation {
                        step,
                        kind: "tool_result".into(),
                        tool_name: Some(tool_name),
                        payload: sanitized,
                    });
                }
                LlmDecision::ProposeFix {
                    tool_name,
                    arguments,
                    what_found,
                    what_to_do,
                    expected_outcome,
                } => {
                    let Some(tool) = harness.manifest.get_tool(&tool_name).cloned() else {
                        let msg = format!("Blocked unknown fix tool '{}' proposed by model.", tool_name);
                        ui.on_state_change(State::Escalated, &msg);
                        return attach_verification(
                            json!({
                                "status": "escalated",
                                "session_id": session_id,
                                "steps_used": step,
                                "reason": msg,
                                "backup_written": backup_written
                            }),
                            last_verification,
                        );
                    };
                    if tool.tool_type != ToolType::WriteAction {
                        let msg = format!(
                            "Tool '{}' is not declared as write_action in manifest.",
                            tool_name
                        );
                        ui.on_state_change(State::Escalated, &msg);
                        return attach_verification(
                            json!({
                                "status": "escalated",
                                "session_id": session_id,
                                "steps_used": step,
                                "reason": msg,
                                "backup_written": backup_written
                            }),
                            last_verification,
                        );
                    }

                    let sig = ActionSignature::new(&tool_name, &arguments);
                    if harness.last_failed_action.as_ref() == Some(&sig) {
                        let msg = format!(
                            "Duplicate-action blocker: refusing to run failing action '{}' with the same arguments twice in a row.",
                            tool_name
                        );
                        ui.on_state_change(State::Escalated, &msg);
                        return attach_verification(
                            json!({
                                "status": "escalated",
                                "session_id": session_id,
                                "steps_used": step,
                                "reason": msg,
                                "backup_written": backup_written
                            }),
                            last_verification,
                        );
                    }

                    let undo_available = tool
                        .undo
                        .as_ref()
                        .map(|u| u.strategy != UndoStrategy::None)
                        .unwrap_or(false);

                    let card = ApprovalCard {
                        tool_name: tool_name.clone(),
                        what_found,
                        what_to_do,
                        expected_outcome,
                        risk_level: tool.risk_level.to_string(),
                        requires_admin: tool.requires_admin,
                        undo_available,
                        arguments: arguments.clone(),
                    };
                    let card_json = json!({
                        "tool_name": card.tool_name,
                        "arguments": card.arguments,
                        "what_found": card.what_found,
                        "what_to_do": card.what_to_do,
                        "expected_outcome": card.expected_outcome,
                        "risk_level": card.risk_level,
                        "requires_admin": card.requires_admin,
                        "undo_available": card.undo_available
                    });

                    ui.on_state_change(
                        State::AwaitingApproval,
                        &format!("Paused session '{}' waiting for '{}'", session_id, tool_name),
                    );

                    self.sessions.insert(
                        session_id.clone(),
                        PausedSession {
                            session_id: session_id.clone(),
                            harness,
                            llm,
                            step,
                            backup_written,
                            pending: PendingApproval {
                                step,
                                tool,
                                arguments,
                                signature: sig,
                            },
                        },
                    );

                    return attach_verification(
                        json!({
                            "status": "awaiting_approval",
                            "session_id": session_id,
                            "steps_used": step,
                            "approval_card": card_json
                        }),
                        last_verification,
                    );
                }
                LlmDecision::Done { summary } => {
                    ui.on_state_change(State::Done, &summary);
                    return attach_verification(
                        json!({
                            "status": "done",
                            "session_id": session_id,
                            "steps_used": step,
                            "summary": summary,
                            "backup_written": backup_written
                        }),
                        last_verification,
                    );
                }
                LlmDecision::Escalate { reason } => {
                    ui.on_state_change(State::Escalated, &reason);
                    return attach_verification(
                        json!({
                            "status": "escalated",
                            "session_id": session_id,
                            "steps_used": step,
                            "reason": reason,
                            "backup_written": backup_written
                        }),
                        last_verification,
                    );
                }
            }
        }
    }
}

pub fn run_stdio_server(
    manifest: Manifest,
    backup_path: PathBuf,
    default_mock: bool,
    default_mock_revert: bool,
) -> io::Result<()> {
    let mut server = McpServer::new(
        manifest,
        backup_path,
        PathBuf::from("model_profile.json"),
        default_mock,
        default_mock_revert,
    );
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out_lock = stdout.lock();
    server.serve(stdin.lock(), &mut out_lock)
}

fn execute_live_diagnose(raw: &Value, use_mock: bool) -> Result<(Value, LlmRequest), String> {
    let mut redactor = Redactor::new();
    let (request, probe_summary, outbound_summary) =
        crate::build_live_diagnose_request(raw, &mut redactor);

    eprintln!(
        "[mcp:privacy] (live_diagnose probe): {}",
        probe_summary.format_summary()
    );
    eprintln!(
        "[mcp:privacy] (live_diagnose outbound check): {}",
        outbound_summary.format_summary()
    );

    let redaction_summary = json!({
        "probe_pass": probe_summary.format_summary(),
        "outbound_check": outbound_summary.format_summary(),
        "total_redacted": probe_summary.total() + outbound_summary.total()
    });

    if use_mock {
        let snapshot = request
            .observations
            .first()
            .map(|o| &o.payload)
            .cloned()
            .unwrap_or_else(|| json!({}));
        let power_source = snapshot
            .get("power_source")
            .and_then(Value::as_str)
            .unwrap_or("Unknown");
        let hz = snapshot
            .get("current_refresh_rate_hz")
            .and_then(Value::as_u64)
            .map(|v| format!("{}Hz", v))
            .unwrap_or_else(|| "unknown".to_string());
        let running_services: Vec<&str> = snapshot
            .get("vendor_services")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|s| s.get("status").and_then(Value::as_str) == Some("Running"))
                    .filter_map(|s| s.get("name").and_then(Value::as_str))
                    .collect()
            })
            .unwrap_or_default();

        let root_cause = if running_services.is_empty() {
            format!(
                "System is on {} at {}; no allowlisted OEM power services are currently running.",
                power_source, hz
            )
        } else {
            format!(
                "System is on {} at {} with OEM service(s) running: {}.",
                power_source,
                hz,
                running_services.join(", ")
            )
        };

        let diagnosis = json!({
            "confidence": "medium",
            "summary": format!("Offline mock read-only diagnosis ({} at {}).", power_source, hz),
            "likely_root_causes": [root_cause],
            "safe_next_checks": [
                "Inspect display refresh rate in Windows Settings > Display > Advanced display.",
                "Verify vendor power utility settings while switching between AC and Battery."
            ],
            "user_recommendations": [
                "Compare refresh rate behavior on AC vs. Battery before changing any vendor services."
            ],
            "redaction_summary": redaction_summary
        });
        return Ok((diagnosis, request));
    }

    let config = HttpLlmConfig::from_env().map_err(|e| e.to_string())?;
    let client = HttpLlmClient::new(config);
    let completion = client.complete_raw(&request).map_err(|e| e.to_string())?;
    let cleaned = strip_markdown_fences(&completion.text);

    let diagnosis = if let Ok(parsed) = serde_json::from_str::<Value>(cleaned) {
        if parsed.is_object() {
            json!({
                "confidence": parsed.get("confidence").cloned().unwrap_or_else(|| json!("unknown")),
                "summary": parsed.get("summary").cloned().unwrap_or_else(|| json!("")),
                "likely_root_causes": parsed.get("likely_root_causes").cloned().unwrap_or_else(|| json!([])),
                "safe_next_checks": parsed.get("safe_next_checks").cloned().unwrap_or_else(|| json!([])),
                "user_recommendations": parsed.get("user_recommendations").cloned().unwrap_or_else(|| json!([])),
                "redaction_summary": redaction_summary
            })
        } else {
            json!({
                "confidence": "unknown",
                "summary": cleaned,
                "likely_root_causes": [],
                "safe_next_checks": [],
                "user_recommendations": [],
                "redaction_summary": redaction_summary
            })
        }
    } else {
        json!({
            "confidence": "unknown",
            "summary": cleaned,
            "likely_root_causes": [],
            "safe_next_checks": [],
            "user_recommendations": [],
            "redaction_summary": redaction_summary
        })
    };

    Ok((diagnosis, request))
}

fn attach_verification(mut payload: Value, verification: Option<Value>) -> Value {
    if let (Some(v), Some(obj)) = (verification, payload.as_object_mut()) {
        obj.insert("verification".to_string(), v);
    }
    payload
}

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i64, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

fn mcp_text_result(id: Value, payload: &Value, is_error: bool) -> Value {
    let text = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    mcp_raw_text_result(id, text, is_error)
}

fn mcp_raw_text_result(id: Value, text: String, is_error: bool) -> Value {
    let mut result = json!({
        "content": [{
            "type": "text",
            "text": text
        }]
    });
    if is_error {
        result["isError"] = json!(true);
    }
    jsonrpc_result(id, result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn make_test_server(tag: &str) -> (McpServer, PathBuf) {
        let manifest = Manifest::load_from_path("fixer.manifest.json").expect("manifest loads");
        let backup = std::env::temp_dir().join(format!("ai_troubleshooter_mcp_{}.json", tag));
        let cache = std::env::temp_dir().join(format!("ai_troubleshooter_mcp_cache_{}.json", tag));
        let _ = fs::remove_file(&backup);
        let _ = fs::remove_file(&cache);
        let mut server = McpServer::new(manifest, backup.clone(), cache, true, false);
        server.skip_sleep = true;
        (server, backup)
    }

    fn parse_mcp_text_json(resp: &Value) -> Value {
        let text = resp["result"]["content"][0]["text"]
            .as_str()
            .expect("MCP content[0].text must be a string");
        serde_json::from_str(text).expect("content text must be valid JSON")
    }

    #[test]
    fn initialize_returns_expected_handshake_and_ignores_notifications() {
        let (mut server, _) = make_test_server("init");

        let init = server
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#)
            .expect("initialize must reply");
        assert_eq!(init["jsonrpc"], "2.0");
        assert_eq!(init["id"], 1);
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init["result"]["serverInfo"]["name"], "ai-troubleshooter-sidecar");
        assert_eq!(init["result"]["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
        assert!(init["result"]["capabilities"]["tools"].is_object());

        let default_ver = server
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{}}"#)
            .expect("initialize must reply");
        assert_eq!(default_ver["result"]["protocolVersion"], "2024-11-05");

        let notif = server
            .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        assert!(notif.is_none());
    }

    #[test]
    fn tools_list_includes_manifest_and_orchestration_tools() {
        let (mut server, _) = make_test_server("list");
        let resp = server
            .handle_line(r#"{"jsonrpc":"2.0","id":10,"method":"tools/list"}"#)
            .expect("tools/list must reply");

        let names: Vec<&str> = resp["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();

        assert!(names.contains(&"get_power_environment"));
        assert!(names.contains(&"pause_vendor_service"));
        assert!(names.contains(&"resume_vendor_service"));
        assert!(names.contains(&"troubleshoot_start"));
        assert!(names.contains(&"troubleshoot_respond"));
        assert!(names.contains(&"probe_model"));
        assert!(names.contains(&"live_diagnose"));
    }

    #[test]
    fn live_diagnose_listed_redacts_and_registers_no_write_actions() {
        let (mut server, backup) = make_test_server("live_diagnose");

        // Verify inputSchema in tools/list.
        let list_resp = server
            .handle_line(r#"{"jsonrpc":"2.0","id":20,"method":"tools/list"}"#)
            .unwrap();
        let live_tool = list_resp["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "live_diagnose")
            .expect("live_diagnose must be listed");
        assert_eq!(live_tool["inputSchema"]["additionalProperties"], false);
        assert_eq!(live_tool["inputSchema"]["properties"]["mock"]["type"], "boolean");

        // Verify redaction, zero write_action tools, and output shape on sensitive telemetry.
        let raw_with_secrets = json!({
            "power_source": "Battery",
            "current_refresh_rate_hz": 165,
            "hostname": "LAPTOP-ASUS4060",
            "config_path": "C:\\Users\\arjun\\AppData\\Local\\LaptopPowerSwitcher\\state.json",
            "local_ip": "192.168.1.42",
            "note": "GROQ_KEY=gsk_super_secret_mcp_999",
            "gpus": [{
                "name": "NVIDIA GeForce RTX 3050 Ti Laptop GPU",
                "driver_version": "32.0.16.2140",
                "pnp_device_id": "PCI\\VEN_10DE&DEV_25A0&SUBSYS_13EC1043",
                "current_refresh_rate_hz": 165
            }],
            "vendor_services": [{
                "name": "ASUSOptimization",
                "status": "Running"
            }]
        });

        let (diag, req) = execute_live_diagnose(&raw_with_secrets, true).unwrap();
        assert!(req.tools.is_empty());

        let req_str = serde_json::to_string(&req).unwrap();
        assert!(!req_str.contains("arjun"));
        assert!(!req_str.contains("LAPTOP-ASUS4060"));
        assert!(!req_str.contains("192.168.1.42"));
        assert!(!req_str.contains("gsk_super_secret_mcp_999"));
        assert!(!req_str.contains("\"write_action\""));
        assert!(req_str.contains("PCI\\\\VEN_10DE&DEV_25A0&SUBSYS_13EC1043"));

        assert!(diag.get("confidence").is_some());
        assert!(diag.get("summary").is_some());
        assert!(diag.get("likely_root_causes").unwrap().is_array());
        assert!(diag.get("safe_next_checks").unwrap().is_array());
        assert!(diag.get("user_recommendations").unwrap().is_array());
        assert!(diag["redaction_summary"]["total_redacted"].as_u64().unwrap() > 0);
        let diag_str = serde_json::to_string(&diag).unwrap();
        assert!(!diag_str.contains("gsk_super_secret_mcp_999"));
        assert!(!diag_str.contains("arjun"));

        // Verify synchronous MCP tools/call with mock: true creates no paused session or backup.
        let call_resp = server
            .handle_line(r#"{"jsonrpc":"2.0","id":21,"method":"tools/call","params":{"name":"live_diagnose","arguments":{"mock":true}}}"#)
            .unwrap();
        assert!(call_resp["result"]["isError"].is_null());
        let call_json = parse_mcp_text_json(&call_resp);
        assert!(call_json.get("confidence").is_some());
        assert!(call_json.get("summary").is_some());
        assert!(call_json.get("likely_root_causes").is_some());
        assert!(call_json.get("safe_next_checks").is_some());
        assert!(call_json.get("user_recommendations").is_some());
        assert!(call_json.get("redaction_summary").is_some());
        assert!(call_json.get("status").is_none());
        assert!(server.sessions.is_empty());
        assert!(!backup.exists());
    }

    #[test]
    fn malformed_json_and_unknown_method_return_standard_errors() {
        let (mut server, _) = make_test_server("errors");

        let parse_err = server
            .handle_line("{not valid json")
            .expect("parse error must reply");
        assert_eq!(parse_err["error"]["code"], -32700);
        assert!(parse_err["id"].is_null());

        let unknown = server
            .handle_line(r#"{"jsonrpc":"2.0","id":99,"method":"nonexistent/method"}"#)
            .expect("unknown method must reply");
        assert_eq!(unknown["id"], 99);
        assert_eq!(unknown["error"]["code"], -32601);

        let bad_params = server
            .handle_line(r#"{"jsonrpc":"2.0","id":100,"method":"tools/call","params":{}}"#)
            .expect("invalid params must reply");
        assert_eq!(bad_params["id"], 100);
        assert_eq!(bad_params["error"]["code"], -32602);
    }

    #[test]
    fn troubleshoot_roundtrip_approve_and_skip() {
        let (mut server, backup) = make_test_server("roundtrip");

        // 1. Approve flow: start -> awaiting_approval -> approve -> done
        let start_resp = server
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"troubleshoot_start","arguments":{"mock":true}}}"#)
            .expect("troubleshoot_start must reply");
        let start_json = parse_mcp_text_json(&start_resp);
        assert_eq!(start_json["status"], "awaiting_approval");
        let sid = start_json["session_id"].as_str().unwrap().to_string();
        assert_eq!(
            start_json["approval_card"]["tool_name"],
            "pause_vendor_service"
        );
        assert_eq!(start_json["approval_card"]["requires_admin"], true);
        assert_eq!(start_json["approval_card"]["undo_available"], true);

        let approve_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "troubleshoot_respond",
                "arguments": {
                    "session_id": sid,
                    "decision": "approve"
                }
            }
        });
        let approve_resp = server
            .handle_line(&approve_req.to_string())
            .expect("troubleshoot_respond must reply");
        let approve_json = parse_mcp_text_json(&approve_resp);
        assert_eq!(approve_json["status"], "done");
        assert_eq!(approve_json["backup_written"], true);
        assert_eq!(approve_json["verification"]["fix_stuck"], true);
        assert!(backup.exists());

        // Reusing a completed session returns -32602.
        let reuse = server.handle_line(&approve_req.to_string()).unwrap();
        assert_eq!(reuse["error"]["code"], -32602);

        // 2. Skip flow: start -> awaiting_approval -> skip -> escalated
        let start2 = server
            .handle_line(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"troubleshoot_start","arguments":{"mock":true}}}"#)
            .unwrap();
        let sid2 = parse_mcp_text_json(&start2)["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        let skip_req = json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "troubleshoot_respond",
                "arguments": {
                    "session_id": sid2,
                    "decision": "skip"
                }
            }
        });
        let skip_resp = server.handle_line(&skip_req.to_string()).unwrap();
        let skip_json = parse_mcp_text_json(&skip_resp);
        assert_eq!(skip_json["status"], "escalated");
        assert_eq!(skip_json["backup_written"], false);

        let _ = fs::remove_file(&backup);
    }
}
