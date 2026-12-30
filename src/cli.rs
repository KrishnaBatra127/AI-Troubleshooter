use crate::llm::LlmRequest;
use crate::model_probe::{is_length_truncated, ModelProfile};
use crate::redactor::RedactionSummary;
use crate::state_machine::{
    ApprovalCard, ApprovalDecision, HarnessUi, PostVerifyDecision, State, VerificationReport,
};
use serde_json::Value;
use std::io::{self, BufRead, Write};
use std::path::Path;

pub fn print_model_probe_report(profile: &ModelProfile, cache_path: &Path, from_cache: bool) {
    let source = if from_cache {
        format!("cached ({})", cache_path.display())
    } else {
        format!("fresh probe (saved to {})", cache_path.display())
    };
    let opt_u32 = |v: Option<u32>| {
        v.map(|n| n.to_string())
            .unwrap_or_else(|| "n/a".to_string())
    };
    println!("\n[MODEL_PROBE] One-time model capability check");
    println!("  Source:                 {}", source);
    println!("  Provider / Model:       {} / {}", profile.provider, profile.model);
    println!("  API URL:                {}", profile.api_url);
    println!("  OK / Valid JSON:        {} / {}", profile.ok, profile.valid_json);
    println!("  Prompt tokens:          {}", opt_u32(profile.prompt_tokens));
    println!("  Completion tokens:      {}", opt_u32(profile.completion_tokens));
    println!("  Reasoning tokens:       {}", opt_u32(profile.reasoning_tokens));
    println!(
        "  Finish reason:          {}",
        profile.finish_reason.as_deref().unwrap_or("n/a")
    );
    match profile.recommended_max_tokens {
        Some(cap) if is_length_truncated(profile.finish_reason.as_deref()) => {
            println!(
                "  Recommended max_tokens: {} (output truncated — raise cap)",
                cap
            );
        }
        Some(cap) => println!("  Recommended max_tokens: {}", cap),
        None => println!("  Recommended max_tokens: n/a"),
    }
    if let Some(err) = &profile.error {
        println!("  Error:                  {}", err);
    }
    println!("  Tested at (unix):       {}", profile.tested_at);
}

pub fn print_live_diagnose_report(
    model: &str,
    provider: &str,
    diagnosis_raw: &str,
    prompt_tokens: Option<u32>,
    completion_tokens: Option<u32>,
    reasoning_tokens: Option<u32>,
) {
    println!("\n[LIVE_DIAGNOSE] Read-only AI diagnosis ({} / {})", provider, model);
    println!("  (No write actions registered or executed; backup_state.json untouched.)");
    if prompt_tokens.is_some() || completion_tokens.is_some() || reasoning_tokens.is_some() {
        let fmt_opt = |v: Option<u32>| v.map(|n| n.to_string()).unwrap_or_else(|| "n/a".into());
        println!(
            "  Tokens: prompt={} completion={} reasoning={}",
            fmt_opt(prompt_tokens),
            fmt_opt(completion_tokens),
            fmt_opt(reasoning_tokens)
        );
    }

    println!("  ┌─ Diagnosis ────────────────────────────────────────────────");
    let cleaned = crate::llm::strip_markdown_fences(diagnosis_raw);
    if let Ok(parsed) = serde_json::from_str::<Value>(cleaned) {
        if let Some(conf) = parsed.get("confidence").and_then(Value::as_str) {
            println!("  │ Confidence: {}", conf);
        }
        if let Some(summary) = parsed.get("summary").and_then(Value::as_str) {
            println!("  │ Summary:    {}", summary);
        }
        if let Some(causes) = parsed.get("likely_root_causes").and_then(Value::as_array) {
            println!("  │ Likely root cause(s):");
            if causes.is_empty() {
                println!("  │   (none — telemetry looks normal)");
            } else {
                for c in causes {
                    if let Some(s) = c.as_str() {
                        println!("  │   - {}", s);
                    }
                }
            }
        }
        if let Some(checks) = parsed.get("safe_next_checks").and_then(Value::as_array) {
            println!("  │ Safe next read-only checks:");
            for c in checks {
                if let Some(s) = c.as_str() {
                    println!("  │   - {}", s);
                }
            }
        }
        if let Some(recs) = parsed.get("user_recommendations").and_then(Value::as_array) {
            println!("  │ User-facing recommendations:");
            for r in recs {
                if let Some(s) = r.as_str() {
                    println!("  │   - {}", s);
                }
            }
        }
    } else {
        for line in cleaned.lines() {
            println!("  │ {}", line);
        }
    }
    println!("  └────────────────────────────────────────────────────────────");
}

pub fn print_live_probe_report(summary: &RedactionSummary, sanitized: &Value) {
    println!("\n[LIVE_PROBE] Read-only Windows power diagnostics (non-Admin)");
    println!(
        "  Privacy (live probe output): {}",
        summary.format_summary()
    );
    println!("  ┌─ Sanitized Probe JSON ─────────────────────────────────────");
    match serde_json::to_string_pretty(sanitized) {
        Ok(pretty) => {
            for line in pretty.lines() {
                println!("  │ {}", line);
            }
        }
        Err(e) => println!("  │ (failed to serialize probe JSON: {})", e),
    }
    println!("  └────────────────────────────────────────────────────────────");
}

pub struct TerminalUi {
    pub always_preview: bool,
    pub auto_approve: bool,
}

impl TerminalUi {
    pub fn new(always_preview: bool, auto_approve: bool) -> Self {
        Self {
            always_preview,
            auto_approve,
        }
    }

    fn read_line(&self, prompt: &str) -> String {
        print!("{}", prompt);
        let _ = io::stdout().flush();
        let stdin = io::stdin();
        let mut line = String::new();
        let _ = stdin.lock().read_line(&mut line);
        line.trim().to_string()
    }
}

impl HarnessUi for TerminalUi {
    fn on_state_change(&mut self, state: State, detail: &str) {
        println!("\n[{}] {}", state, detail);
    }

    fn on_redaction(&mut self, stage: &str, summary: &RedactionSummary) {
        println!("  Privacy ({}): {}", stage, summary.format_summary());
    }

    fn maybe_preview_payload(&mut self, request: &LlmRequest) {
        let show = if self.always_preview {
            true
        } else if self.auto_approve {
            false
        } else {
            let answer = self.read_line("  Preview exact sanitized JSON payload before sending? [y/N]: ");
            matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes" | "p" | "preview")
        };

        if show {
            println!("  ┌─ Sanitized Outbound Payload ───────────────────────────────");
            match serde_json::to_string_pretty(request) {
                Ok(pretty) => {
                    for line in pretty.lines() {
                        println!("  │ {}", line);
                    }
                }
                Err(e) => println!("  │ (failed to serialize payload: {})", e),
            }
            println!("  └────────────────────────────────────────────────────────────");
        }
    }

    fn request_approval(&mut self, card: &ApprovalCard) -> ApprovalDecision {
        let yes_no = |b: bool| if b { "Yes" } else { "No" };
        println!("  ┌──────────────────── Approval Card ─────────────────────────");
        println!("  │ Action:             {}", card.tool_name);
        println!("  │ Arguments:          {}", card.arguments);
        println!("  │ What it found:      {}", card.what_found);
        println!("  │ What it wants to do: {}", card.what_to_do);
        println!("  │ Expected outcome:   {}", card.expected_outcome);
        println!("  │ Risk level:         {}", card.risk_level);
        println!("  │ Requires Admin/UAC: {}", yes_no(card.requires_admin));
        println!("  │ Undo available:     {}", yes_no(card.undo_available));
        println!("  └────────────────────────────────────────────────────────────");

        if self.auto_approve {
            println!("  Choice (--auto-approve): Approve");
            return ApprovalDecision::Approve;
        }

        loop {
            let choice = self
                .read_line("  [A]pprove / [S]kip / [C]ancel: ")
                .to_ascii_lowercase();
            match choice.as_str() {
                "a" | "approve" => return ApprovalDecision::Approve,
                "s" | "skip" | "" => return ApprovalDecision::Skip,
                "c" | "cancel" => return ApprovalDecision::Cancel,
                _ => println!("  Please enter A (approve), S (skip), or C (cancel)."),
            }
        }
    }

    fn on_backup_written(&mut self, path: &Path) {
        println!("  Backup flushed to disk: {}", path.display());
    }

    fn on_verifying_start(&mut self, sensor_tool: &str, delay_seconds: u64) {
        println!(
            "  Waiting {}s for state to settle before running '{}'...",
            delay_seconds, sensor_tool
        );
    }

    fn on_verification_result(&mut self, report: &VerificationReport) {
        let status = if report.fix_stuck {
            "FIX STUCK"
        } else {
            "DID NOT STICK"
        };
        let hz_line = match (report.before_refresh_hz, report.after_refresh_hz) {
            (Some(b), Some(a)) => format!(" ({}Hz -> {}Hz)", b, a),
            (_, Some(a)) => format!(" (now {}Hz)", a),
            _ => String::new(),
        };
        println!(
            "  Verification [{}]{} (sensor '{}' after {}s): {}",
            status, hz_line, report.sensor_tool, report.delay_seconds, report.detail
        );
    }

    fn request_post_verify_action(&mut self, report: &VerificationReport) -> PostVerifyDecision {
        if self.auto_approve {
            println!("  Post-verify choice (--auto-approve): Continue");
            return PostVerifyDecision::Continue;
        }

        let prompt = if report.fix_stuck {
            "  Post-apply action: [C]ontinue / [U]ndo (roll back): "
        } else {
            "  Fix did not stick — [U]ndo (roll back) / [C]ontinue (let harness handle): "
        };

        loop {
            let choice = self.read_line(prompt).to_ascii_lowercase();
            match choice.as_str() {
                "c" | "continue" => return PostVerifyDecision::Continue,
                "u" | "undo" => return PostVerifyDecision::Undo,
                "" if report.fix_stuck => return PostVerifyDecision::Continue,
                "" => return PostVerifyDecision::Undo,
                _ => println!("  Please enter C (continue) or U (undo)."),
            }
        }
    }

    fn on_info(&mut self, message: &str) {
        println!("  -> {}", message);
    }
}
