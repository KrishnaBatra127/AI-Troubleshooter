use crate::llm::{default_system_instructions, LlmClient, LlmDecision, LlmRequest, Observation};
use crate::manifest::{Manifest, ToolSpec, ToolType, UndoSpec, UndoStrategy};
use crate::mock_tools::MockEnvironment;
use crate::redactor::{RedactionSummary, Redactor};
use serde::Serialize;
use serde_json::{json, Value};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEFAULT_MAX_STEPS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Discovering,
    Thinking,
    AwaitingApproval,
    Applying,
    Verifying,
    Done,
    RolledBack,
    Escalated,
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            State::Discovering => "DISCOVERING",
            State::Thinking => "THINKING",
            State::AwaitingApproval => "AWAITING_APPROVAL",
            State::Applying => "APPLYING",
            State::Verifying => "VERIFYING",
            State::Done => "DONE",
            State::RolledBack => "ROLLED_BACK",
            State::Escalated => "ESCALATED",
        };
        write!(f, "{}", s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    Approve,
    Skip,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostVerifyDecision {
    Continue,
    Undo,
}

#[derive(Debug, Clone)]
pub struct ApprovalCard {
    pub tool_name: String,
    pub what_found: String,
    pub what_to_do: String,
    pub expected_outcome: String,
    pub risk_level: String,
    pub requires_admin: bool,
    pub undo_available: bool,
    pub arguments: Value,
}

#[derive(Debug, Clone)]
pub struct VerificationReport {
    pub sensor_tool: String,
    pub delay_seconds: u64,
    pub fix_stuck: bool,
    pub before_refresh_hz: Option<u64>,
    pub after_refresh_hz: Option<u64>,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupState {
    pub timestamp_unix: u64,
    pub step: usize,
    pub app_name: String,
    pub action_tool: String,
    pub action_arguments: Value,
    pub undo: UndoSpec,
    pub pre_action_snapshot: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActionSignature {
    tool_name: String,
    canonical_args: String,
}

impl ActionSignature {
    pub(crate) fn new(tool_name: &str, args: &Value) -> Self {
        Self {
            tool_name: tool_name.to_string(),
            canonical_args: serde_json::to_string(args).unwrap_or_default(),
        }
    }
}

/// Callbacks so the state machine stays decoupled from terminal I/O and easy to unit-test.
pub trait HarnessUi {
    fn on_state_change(&mut self, state: State, detail: &str);
    fn on_redaction(&mut self, stage: &str, summary: &RedactionSummary);
    fn maybe_preview_payload(&mut self, request: &LlmRequest);
    fn request_approval(&mut self, card: &ApprovalCard) -> ApprovalDecision;
    fn on_backup_written(&mut self, path: &Path);
    fn on_verifying_start(&mut self, sensor_tool: &str, delay_seconds: u64);
    fn on_verification_result(&mut self, report: &VerificationReport);
    fn request_post_verify_action(&mut self, report: &VerificationReport) -> PostVerifyDecision;
    fn on_info(&mut self, message: &str);
}

#[derive(Debug, Clone)]
pub struct HarnessOutcome {
    pub final_state: State,
    pub steps_used: usize,
    pub message: String,
    pub backup_written: bool,
}

pub struct Harness {
    pub manifest: Manifest,
    pub env: MockEnvironment,
    pub redactor: Redactor,
    pub max_steps: usize,
    pub backup_path: PathBuf,
    pub skip_sleep: bool,
    pub(crate) observations: Vec<Observation>,
    pub(crate) last_snapshot: Option<Value>,
    pub(crate) last_failed_action: Option<ActionSignature>,
    pub(crate) last_applied_action: Option<(ToolSpec, Value)>,
}

impl Harness {
    pub fn new(manifest: Manifest, env: MockEnvironment, backup_path: PathBuf) -> Self {
        Self {
            manifest,
            env,
            redactor: Redactor::new(),
            max_steps: DEFAULT_MAX_STEPS,
            backup_path,
            skip_sleep: false,
            observations: Vec::new(),
            last_snapshot: None,
            last_failed_action: None,
            last_applied_action: None,
        }
    }

    pub fn run(&mut self, llm: &dyn LlmClient, ui: &mut dyn HarnessUi) -> HarnessOutcome {
        let mut step = 0usize;
        let mut backup_written = false;

        // ── DISCOVERING ────────────────────────────────────────────────
        ui.on_state_change(State::Discovering, "Running initial read-only diagnostic sensor");
        if let Some(sensor) = self.manifest.first_read_only_tool().cloned() {
            let raw = self.env.execute(&sensor.name, &json!({}));
            let (sanitized, summary) = self.redactor.redact_json(&raw.output);
            ui.on_redaction(&format!("tool output ({})", sensor.name), &summary);
            self.last_snapshot = Some(sanitized.clone());
            self.observations.push(Observation {
                step,
                kind: "tool_result".into(),
                tool_name: Some(sensor.name),
                payload: sanitized,
            });
        } else {
            ui.on_state_change(State::Escalated, "Manifest has no read_only discovery tool");
            return HarnessOutcome {
                final_state: State::Escalated,
                steps_used: step,
                message: "No read_only tool available for discovery.".into(),
                backup_written,
            };
        }

        // ── BOUNDED LOOP ───────────────────────────────────────────────
        loop {
            step += 1;
            if step > self.max_steps {
                let msg = format!(
                    "Reached max_steps guard ({}). Stopping safely and escalating.",
                    self.max_steps
                );
                ui.on_state_change(State::Escalated, &msg);
                return HarnessOutcome {
                    final_state: State::Escalated,
                    steps_used: self.max_steps,
                    message: msg,
                    backup_written,
                };
            }

            // ── THINKING ───────────────────────────────────────────────
            ui.on_state_change(
                State::Thinking,
                &format!("Step {}/{} — consulting {}", step, self.max_steps, llm.name()),
            );

            let request = self.build_sanitized_request(step, ui);
            ui.maybe_preview_payload(&request);

            let decision = match llm.decide(&request) {
                Ok(d) => d,
                Err(e) => {
                    let msg = format!("LLM decision failed: {}", e);
                    ui.on_state_change(State::Escalated, &msg);
                    return HarnessOutcome {
                        final_state: State::Escalated,
                        steps_used: step,
                        message: msg,
                        backup_written,
                    };
                }
            };

            match decision {
                LlmDecision::CallTool {
                    tool_name,
                    arguments,
                    reasoning,
                } => {
                    let Some(tool) = self.manifest.get_tool(&tool_name).cloned() else {
                        let msg = format!("Blocked unknown tool '{}' proposed by model.", tool_name);
                        ui.on_state_change(State::Escalated, &msg);
                        return HarnessOutcome {
                            final_state: State::Escalated,
                            steps_used: step,
                            message: msg,
                            backup_written,
                        };
                    };
                    if tool.tool_type != ToolType::ReadOnly {
                        let msg = format!(
                            "Blocked unapproved write_action '{}' inside call_tool.",
                            tool_name
                        );
                        ui.on_state_change(State::Escalated, &msg);
                        return HarnessOutcome {
                            final_state: State::Escalated,
                            steps_used: step,
                            message: msg,
                            backup_written,
                        };
                    }

                    ui.on_info(&format!("Calling read-only tool '{}': {}", tool_name, reasoning));
                    let raw = self.env.execute(&tool_name, &arguments);
                    let (sanitized, summary) = self.redactor.redact_json(&raw.output);
                    ui.on_redaction(&format!("tool output ({})", tool_name), &summary);
                    self.last_snapshot = Some(sanitized.clone());
                    self.observations.push(Observation {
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
                    let Some(tool) = self.manifest.get_tool(&tool_name).cloned() else {
                        let msg = format!("Blocked unknown fix tool '{}' proposed by model.", tool_name);
                        ui.on_state_change(State::Escalated, &msg);
                        return HarnessOutcome {
                            final_state: State::Escalated,
                            steps_used: step,
                            message: msg,
                            backup_written,
                        };
                    };
                    if tool.tool_type != ToolType::WriteAction {
                        let msg = format!(
                            "Tool '{}' is not declared as write_action in manifest.",
                            tool_name
                        );
                        ui.on_state_change(State::Escalated, &msg);
                        return HarnessOutcome {
                            final_state: State::Escalated,
                            steps_used: step,
                            message: msg,
                            backup_written,
                        };
                    }

                    // Duplicate-action blocker: refuse repeating the exact same failing action twice in a row.
                    let sig = ActionSignature::new(&tool_name, &arguments);
                    if self.last_failed_action.as_ref() == Some(&sig) {
                        let msg = format!(
                            "Duplicate-action blocker: refusing to run failing action '{}' with the same arguments twice in a row.",
                            tool_name
                        );
                        ui.on_state_change(State::Escalated, &msg);
                        return HarnessOutcome {
                            final_state: State::Escalated,
                            steps_used: step,
                            message: msg,
                            backup_written,
                        };
                    }

                    let undo_available = tool
                        .undo
                        .as_ref()
                        .map(|u| u.strategy != UndoStrategy::None)
                        .unwrap_or(false);

                    // ── AWAITING_APPROVAL ──────────────────────────────
                    ui.on_state_change(
                        State::AwaitingApproval,
                        &format!("Waiting for user decision on '{}'", tool_name),
                    );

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

                    match ui.request_approval(&card) {
                        ApprovalDecision::Skip => {
                            ui.on_info(&format!("Skipped '{}'. No system changes made.", tool_name));
                            self.observations.push(Observation {
                                step,
                                kind: "action_skipped".into(),
                                tool_name: Some(tool_name),
                                payload: json!({ "status": "skipped_by_user" }),
                            });
                            continue;
                        }
                        ApprovalDecision::Cancel => {
                            let msg = "Cancelled by user before applying any changes; environment untouched."
                                .to_string();
                            ui.on_state_change(State::Escalated, &msg);
                            return HarnessOutcome {
                                final_state: State::Escalated,
                                steps_used: step,
                                message: msg,
                                backup_written,
                            };
                        }
                        ApprovalDecision::Approve => {}
                    }

                    // Write and flush backup_state.json BEFORE applying any write_action.
                    let before_hz = self
                        .last_snapshot
                        .as_ref()
                        .and_then(|v| v.get("current_refresh_rate_hz"))
                        .and_then(Value::as_u64);

                    let undo_spec = tool.undo.clone().unwrap();
                    let backup = BackupState {
                        timestamp_unix: unix_timestamp(),
                        step,
                        app_name: self.manifest.app_name.clone(),
                        action_tool: tool_name.clone(),
                        action_arguments: arguments.clone(),
                        undo: undo_spec,
                        pre_action_snapshot: self.last_snapshot.clone(),
                    };
                    if let Err(e) = write_and_flush_backup(&self.backup_path, &backup) {
                        let msg = format!(
                            "Refusing to apply '{}': failed to write backup_state.json ({}).",
                            tool_name, e
                        );
                        ui.on_state_change(State::Escalated, &msg);
                        return HarnessOutcome {
                            final_state: State::Escalated,
                            steps_used: step,
                            message: msg,
                            backup_written,
                        };
                    }
                    backup_written = true;
                    ui.on_backup_written(&self.backup_path);

                    // ── APPLYING ───────────────────────────────────────
                    ui.on_state_change(
                        State::Applying,
                        &format!("Executing write_action '{}'", tool_name),
                    );
                    let raw = self.env.execute(&tool_name, &arguments);
                    let (sanitized, summary) = self.redactor.redact_json(&raw.output);
                    ui.on_redaction(&format!("tool output ({})", tool_name), &summary);

                    self.observations.push(Observation {
                        step,
                        kind: "action_result".into(),
                        tool_name: Some(tool_name.clone()),
                        payload: json!({
                            "success": raw.success,
                            "output": sanitized
                        }),
                    });

                    if !raw.success {
                        self.last_failed_action = Some(sig);
                        ui.on_info(&format!(
                            "Action '{}' reported failure; duplicate-action blocker armed.",
                            tool_name
                        ));
                        continue;
                    }

                    self.last_failed_action = None;
                    self.last_applied_action = Some((tool.clone(), arguments.clone()));

                    // ── VERIFYING ──────────────────────────────────────
                    let verify = tool.verify_sensor.as_ref().unwrap();
                    ui.on_state_change(
                        State::Verifying,
                        &format!(
                            "Waiting {}s, then running sensor '{}'",
                            verify.delay_seconds, verify.tool_name
                        ),
                    );
                    ui.on_verifying_start(&verify.tool_name, verify.delay_seconds);
                    if !self.skip_sleep && verify.delay_seconds > 0 {
                        thread::sleep(Duration::from_secs(verify.delay_seconds));
                    }

                    if let Some(revert_note) = self.env.tick_verify_delay() {
                        ui.on_info(&revert_note);
                    }

                    let verify_raw = self.env.execute(&verify.tool_name, &json!({}));
                    let (verify_sanitized, verify_summary) =
                        self.redactor.redact_json(&verify_raw.output);
                    ui.on_redaction(&format!("sensor output ({})", verify.tool_name), &verify_summary);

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

                    self.last_snapshot = Some(verify_sanitized);
                    // Store only changed/summary fields to avoid repeating the full DISCOVERING snapshot.
                    self.observations.push(Observation {
                        step,
                        kind: "verification_result".into(),
                        tool_name: Some(verify.tool_name.clone()),
                        payload: json!({
                            "fix_stuck": fix_stuck,
                            "before_refresh_rate_hz": before_hz,
                            "current_refresh_rate_hz": after_hz,
                            "refresh_rate_override_detected": override_still_active,
                            "vendor_service_status": vendor_service_status,
                            "summary": detail
                        }),
                    });

                    if !fix_stuck {
                        self.last_failed_action = Some(sig);
                    }

                    // Post-apply Undo is offered only after a write_action has been applied.
                    if ui.request_post_verify_action(&report) == PostVerifyDecision::Undo {
                        let msg = self.perform_rollback(ui);
                        ui.on_state_change(State::RolledBack, &msg);
                        return HarnessOutcome {
                            final_state: State::RolledBack,
                            steps_used: step,
                            message: msg,
                            backup_written,
                        };
                    }
                }

                LlmDecision::Done { summary } => {
                    ui.on_state_change(State::Done, &summary);
                    return HarnessOutcome {
                        final_state: State::Done,
                        steps_used: step,
                        message: summary,
                        backup_written,
                    };
                }

                LlmDecision::Escalate { reason } => {
                    ui.on_state_change(State::Escalated, &reason);
                    return HarnessOutcome {
                        final_state: State::Escalated,
                        steps_used: step,
                        message: reason,
                        backup_written,
                    };
                }
            }
        }
    }

    pub(crate) fn build_sanitized_request(&mut self, step: usize, ui: &mut dyn HarnessUi) -> LlmRequest {
        // Defense-in-depth: run redactor again right before anything leaves the laptop.
        let mut outbound_summary = RedactionSummary::default();
        let mut sanitized_obs = Vec::with_capacity(self.observations.len());
        for obs in &self.observations {
            let (clean_payload, s) = self.redactor.redact_json(&obs.payload);
            outbound_summary.paths += s.paths;
            outbound_summary.users += s.users;
            outbound_summary.hosts += s.hosts;
            outbound_summary.ips += s.ips;
            outbound_summary.emails += s.emails;
            outbound_summary.sids += s.sids;
            outbound_summary.macs += s.macs;
            outbound_summary.serials += s.serials;
            outbound_summary.secrets += s.secrets;
            sanitized_obs.push(Observation {
                step: obs.step,
                kind: obs.kind.clone(),
                tool_name: obs.tool_name.clone(),
                payload: clean_payload,
            });
        }
        ui.on_redaction("outbound LLM payload check", &outbound_summary);

        LlmRequest {
            app_name: self.manifest.app_name.clone(),
            step,
            max_steps: self.max_steps,
            system_instructions: default_system_instructions(),
            tools: self.manifest.tools.clone(),
            observations: sanitized_obs,
        }
    }

    pub(crate) fn perform_rollback(&mut self, ui: &mut dyn HarnessUi) -> String {
        let Some((tool, args)) = self.last_applied_action.clone() else {
            return "Rolled back before applying any changes; environment untouched.".to_string();
        };

        let Some(undo) = tool.undo else {
            return format!("No undo strategy configured for '{}'.", tool.name);
        };

        match undo.strategy {
            UndoStrategy::Command => {
                if let Some(undo_tool) = undo.tool_name {
                    ui.on_info(&format!("Running undo tool '{}'...", undo_tool));
                    let raw = self.env.execute(&undo_tool, &args);
                    let (_, summary) = self.redactor.redact_json(&raw.output);
                    ui.on_redaction(&format!("undo output ({})", undo_tool), &summary);
                    if raw.success {
                        format!(
                            "Rolled back '{}' using undo tool '{}'.",
                            tool.name, undo_tool
                        )
                    } else {
                        format!(
                            "Attempted rollback of '{}' using '{}', but undo reported failure.",
                            tool.name, undo_tool
                        )
                    }
                } else {
                    "Undo strategy 'command' had no tool_name.".to_string()
                }
            }
            UndoStrategy::BackupFile => {
                format!(
                    "Restore '{}' from backup file '{}' (state saved in {}).",
                    tool.name,
                    undo.backup_target.unwrap_or_default(),
                    self.backup_path.display()
                )
            }
            UndoStrategy::None => format!(
                "No automatic undo available for '{}'; no further changes made.",
                tool.name
            ),
        }
    }
}

pub(crate) fn write_and_flush_backup(path: &Path, backup: &BackupState) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let json = serde_json::to_vec_pretty(backup)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    file.write_all(&json)?;
    file.flush()?;
    file.sync_all()?;
    Ok(())
}

pub(crate) fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::MockLlmClient;
    use std::cell::Cell;

    struct ScriptedUi {
        decision: ApprovalDecision,
        post_verify: PostVerifyDecision,
        backup_seen: bool,
        verified_stuck: Option<bool>,
        saw_full_snapshot_in_verify: bool,
    }

    impl HarnessUi for ScriptedUi {
        fn on_state_change(&mut self, _state: State, _detail: &str) {}
        fn on_redaction(&mut self, _stage: &str, _summary: &RedactionSummary) {}
        fn maybe_preview_payload(&mut self, request: &LlmRequest) {
            for obs in &request.observations {
                if obs.kind == "verification_result" && obs.payload.get("snapshot").is_some() {
                    self.saw_full_snapshot_in_verify = true;
                }
            }
        }
        fn request_approval(&mut self, _card: &ApprovalCard) -> ApprovalDecision {
            self.decision
        }
        fn on_backup_written(&mut self, path: &Path) {
            self.backup_seen = path.exists();
        }
        fn on_verifying_start(&mut self, _sensor_tool: &str, _delay_seconds: u64) {}
        fn on_verification_result(&mut self, report: &VerificationReport) {
            self.verified_stuck = Some(report.fix_stuck);
        }
        fn request_post_verify_action(&mut self, _report: &VerificationReport) -> PostVerifyDecision {
            self.post_verify
        }
        fn on_info(&mut self, _message: &str) {}
    }

    struct RepeatingFailLlm {
        calls: Cell<usize>,
    }

    impl LlmClient for RepeatingFailLlm {
        fn name(&self) -> &str {
            "RepeatingFailLlm"
        }

        fn decide(&self, _request: &LlmRequest) -> Result<LlmDecision, crate::llm::LlmError> {
            self.calls.set(self.calls.get() + 1);
            Ok(LlmDecision::ProposeFix {
                tool_name: "pause_vendor_service".into(),
                arguments: json!({ "service_name": "NonExistentService" }),
                what_found: "test".into(),
                what_to_do: "test".into(),
                expected_outcome: "test".into(),
            })
        }
    }

    fn load_sample_manifest() -> Manifest {
        Manifest::load_from_path("fixer.manifest.json").expect("sample manifest must validate")
    }

    #[test]
    fn mock_end_to_end_approve_writes_backup_verifies_and_finishes() {
        let backup_path = std::env::temp_dir().join("ai_troubleshooter_test_approve.json");
        let _ = fs::remove_file(&backup_path);

        let mut harness = Harness::new(
            load_sample_manifest(),
            MockEnvironment::default(),
            backup_path.clone(),
        );
        harness.skip_sleep = true;

        let mut ui = ScriptedUi {
            decision: ApprovalDecision::Approve,
            post_verify: PostVerifyDecision::Continue,
            backup_seen: false,
            verified_stuck: None,
            saw_full_snapshot_in_verify: false,
        };

        let outcome = harness.run(&MockLlmClient::default(), &mut ui);
        assert_eq!(outcome.final_state, State::Done);
        assert!(outcome.backup_written);
        assert!(ui.backup_seen);
        assert_eq!(ui.verified_stuck, Some(true));
        assert!(!ui.saw_full_snapshot_in_verify);
        assert!(backup_path.exists());

        let saved: Value =
            serde_json::from_str(&fs::read_to_string(&backup_path).unwrap()).unwrap();
        assert_eq!(saved["action_tool"], "pause_vendor_service");
        let _ = fs::remove_file(&backup_path);
    }

    #[test]
    fn skip_escalates_without_modifying_environment() {
        let backup_path = std::env::temp_dir().join("ai_troubleshooter_test_skip.json");
        let _ = fs::remove_file(&backup_path);

        let mut harness = Harness::new(
            load_sample_manifest(),
            MockEnvironment::default(),
            backup_path.clone(),
        );
        harness.skip_sleep = true;

        let mut ui = ScriptedUi {
            decision: ApprovalDecision::Skip,
            post_verify: PostVerifyDecision::Continue,
            backup_seen: false,
            verified_stuck: None,
            saw_full_snapshot_in_verify: false,
        };

        let outcome = harness.run(&MockLlmClient::default(), &mut ui);
        assert_eq!(outcome.final_state, State::Escalated);
        assert!(!outcome.backup_written);
        assert_eq!(harness.env.current_refresh_rate_hz, 165);
    }

    #[test]
    fn duplicate_action_blocker_stops_repeating_failure() {
        let backup_path = std::env::temp_dir().join("ai_troubleshooter_test_dup.json");
        let _ = fs::remove_file(&backup_path);

        let mut harness = Harness::new(
            load_sample_manifest(),
            MockEnvironment::default(),
            backup_path.clone(),
        );
        harness.skip_sleep = true;

        let mut ui = ScriptedUi {
            decision: ApprovalDecision::Approve,
            post_verify: PostVerifyDecision::Continue,
            backup_seen: false,
            verified_stuck: None,
            saw_full_snapshot_in_verify: false,
        };

        let llm = RepeatingFailLlm {
            calls: Cell::new(0),
        };
        let outcome = harness.run(&llm, &mut ui);
        assert_eq!(outcome.final_state, State::Escalated);
        assert!(outcome.message.contains("Duplicate-action blocker"));
        assert_eq!(llm.calls.get(), 2);
        let _ = fs::remove_file(&backup_path);
    }

    #[test]
    fn oem_revert_detects_failure_and_rolls_back_via_undo() {
        let backup_path = std::env::temp_dir().join("ai_troubleshooter_test_revert_undo.json");
        let _ = fs::remove_file(&backup_path);

        let mut harness = Harness::new(
            load_sample_manifest(),
            MockEnvironment::default().with_oem_revert(true),
            backup_path.clone(),
        );
        harness.skip_sleep = true;

        let mut ui = ScriptedUi {
            decision: ApprovalDecision::Approve,
            post_verify: PostVerifyDecision::Undo,
            backup_seen: false,
            verified_stuck: None,
            saw_full_snapshot_in_verify: false,
        };

        let outcome = harness.run(&MockLlmClient::new(true), &mut ui);
        assert_eq!(outcome.final_state, State::RolledBack);
        assert!(outcome.backup_written);
        assert_eq!(ui.verified_stuck, Some(false));
        assert!(outcome.message.contains("resume_vendor_service"));
        assert!(harness.env.armoury_crate_running);
        assert_eq!(harness.env.current_refresh_rate_hz, 165);
        let _ = fs::remove_file(&backup_path);
    }

    #[test]
    fn oem_revert_triggers_duplicate_action_blocker_on_continue() {
        let backup_path = std::env::temp_dir().join("ai_troubleshooter_test_revert_dup.json");
        let _ = fs::remove_file(&backup_path);

        let mut harness = Harness::new(
            load_sample_manifest(),
            MockEnvironment::default().with_oem_revert(true),
            backup_path.clone(),
        );
        harness.skip_sleep = true;

        let mut ui = ScriptedUi {
            decision: ApprovalDecision::Approve,
            post_verify: PostVerifyDecision::Continue,
            backup_seen: false,
            verified_stuck: None,
            saw_full_snapshot_in_verify: false,
        };

        let outcome = harness.run(&MockLlmClient::new(true), &mut ui);
        assert_eq!(outcome.final_state, State::Escalated);
        assert!(outcome.backup_written);
        assert_eq!(ui.verified_stuck, Some(false));
        assert!(!ui.saw_full_snapshot_in_verify);
        assert!(outcome.message.contains("Duplicate-action blocker"));
        let _ = fs::remove_file(&backup_path);
    }
}
