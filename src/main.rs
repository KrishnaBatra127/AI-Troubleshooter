mod cli;
mod llm;
mod manifest;
mod mcp;
mod mock_tools;
mod model_probe;
mod redactor;
mod state_machine;
mod windows_probe;

use cli::{
    print_live_diagnose_report, print_live_probe_report, print_model_probe_report, TerminalUi,
};
use llm::{HttpLlmClient, HttpLlmConfig, LlmClient, LlmRequest, MockLlmClient, Observation};
use manifest::Manifest;
use mock_tools::MockEnvironment;
use redactor::{RedactionSummary, Redactor};
use serde_json::Value;
use state_machine::{Harness, State};
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

struct CliArgs {
    mock: bool,
    mock_revert: bool,
    mcp: bool,
    live_probe: bool,
    live_diagnose: bool,
    probe_model: bool,
    retest_model: bool,
    manifest_path: PathBuf,
    backup_path: PathBuf,
    preview: bool,
    auto_approve: bool,
    help: bool,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut args = CliArgs {
        mock: false,
        mock_revert: false,
        mcp: false,
        live_probe: false,
        live_diagnose: false,
        probe_model: false,
        retest_model: false,
        manifest_path: PathBuf::from("fixer.manifest.json"),
        backup_path: PathBuf::from("backup_state.json"),
        preview: false,
        auto_approve: false,
        help: false,
    };

    let mut iter = env::args().skip(1);
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--mock" => args.mock = true,
            "--mock-revert" => {
                args.mock = true;
                args.mock_revert = true;
            }
            "--mcp" => args.mcp = true,
            "--live-probe" => args.live_probe = true,
            "--live-diagnose" => args.live_diagnose = true,
            "--probe-model" => args.probe_model = true,
            "--retest-model" => {
                args.probe_model = true;
                args.retest_model = true;
            }
            "--preview" => args.preview = true,
            "--auto-approve" => args.auto_approve = true,
            "--help" | "-h" => args.help = true,
            "--manifest" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--manifest requires a file path".to_string())?;
                args.manifest_path = PathBuf::from(val);
            }
            "--backup" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--backup requires a file path".to_string())?;
                args.backup_path = PathBuf::from(val);
            }
            other => {
                return Err(format!("unknown argument '{}'. Run with --help for usage.", other));
            }
        }
    }

    Ok(args)
}

fn print_usage() {
    println!(
        r#"AI Troubleshooter Harness (Prototype)

USAGE:
  ai-troubleshooter [OPTIONS]

OPTIONS:
  --mcp               Run MCP JSON-RPC 2.0 server over stdin/stdout (logs go to stderr)
  --live-probe        Run real non-Admin Windows power probe, redact, print JSON, and exit
  --live-diagnose     Run real read-only probe, redact, ask LLM for diagnosis (no write actions)
  --probe-model       Run cached one-time synthetic probe for configured LLM and exit
  --retest-model      Force a fresh one-time synthetic model probe (updates model_profile.json)
  --mock              Use offline MockLlmClient (no API key or credits needed)
  --mock-revert       Same as --mock, plus simulate OEM reverting to 165Hz during VERIFYING
  --manifest <path>   Path to fixer.manifest.json (default: fixer.manifest.json)
  --backup <path>     Path to backup_state.json (default: backup_state.json)
  --preview           Always print the sanitized outbound JSON payload
  --auto-approve      Automatically approve proposed write actions (for smoke tests)
  -h, --help          Show this help text

ENVIRONMENT VARIABLES (optional local .env file loaded without overriding existing env vars):
  TROUBLESHOOTER_PROVIDER  groq, openai (default), ollama, or gemini
  TROUBLESHOOTER_API_KEY   API key (fallbacks: GROQ_API_KEY / OPENAI_API_KEY / GEMINI_API_KEY)
  TROUBLESHOOTER_MODEL     Optional model name override over provider preset
  TROUBLESHOOTER_API_URL   Optional endpoint override over provider preset
"#
    );
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {}", e);
            return ExitCode::from(1);
        }
    };

    if args.help {
        print_usage();
        return ExitCode::SUCCESS;
    }

    // Load optional local `.env` before reading any LLM config (never overrides existing env vars).
    llm::load_dotenv();

    if args.mcp {
        let manifest = match Manifest::load_from_path(&args.manifest_path) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("error: {}", e);
                return ExitCode::from(1);
            }
        };
        if let Err(e) = mcp::run_stdio_server(manifest, args.backup_path, args.mock, args.mock_revert)
        {
            eprintln!("error: MCP server I/O failure: {}", e);
            return ExitCode::from(1);
        }
        return ExitCode::SUCCESS;
    }

    if args.live_probe {
        println!("============================================================");
        println!("AI Troubleshooter Sidecar Prototype");
        println!("Mode:           LIVE PROBE (read-only, non-Admin)");
        println!("============================================================");

        let raw = match windows_probe::run_get_power_environment() {
            Ok(data) => data,
            Err(e) => {
                eprintln!("error: {}", e);
                return ExitCode::from(1);
            }
        };

        let mut redactor = Redactor::new();
        let (sanitized, summary) = redactor.redact_json(&raw);
        print_live_probe_report(&summary, &sanitized);
        return ExitCode::SUCCESS;
    }

    if args.live_diagnose {
        return run_live_diagnose(args.preview);
    }

    if args.probe_model {
        println!("============================================================");
        println!("AI Troubleshooter Sidecar Prototype");
        println!(
            "Mode:           {}",
            if args.retest_model {
                "MODEL PROBE (forced retest)"
            } else {
                "MODEL PROBE (cached)"
            }
        );
        println!("============================================================");

        let config = match HttpLlmConfig::from_env() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("error: {}", e);
                return ExitCode::from(1);
            }
        };

        let cache_path = PathBuf::from("model_profile.json");
        let from_cache =
            !args.retest_model && model_probe::load_cached_profile(&config, &cache_path).is_some();
        let profile = model_probe::load_or_run_probe(&config, &cache_path, args.retest_model);
        print_model_probe_report(&profile, &cache_path, from_cache);
        return if profile.ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(2)
        };
    }

    let manifest = match Manifest::load_from_path(&args.manifest_path) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("error: {}", e);
            return ExitCode::from(1);
        }
    };

    println!("============================================================");
    println!("AI Troubleshooter Sidecar Prototype");
    println!("Target app:     {} (manifest v{})", manifest.app_name, manifest.schema_version);
    println!("Tools loaded:   {}", manifest.tools.len());
    println!(
        "Mode:           {}",
        if args.mock_revert {
            "MOCK REVERT (offline, OEM reverts during verify)"
        } else if args.mock {
            "MOCK (offline)"
        } else {
            "CLOUD HTTP"
        }
    );
    println!("============================================================");

    let llm: Box<dyn LlmClient> = if args.mock {
        Box::new(MockLlmClient::new(args.mock_revert))
    } else {
        match HttpLlmClient::from_env() {
            Ok(client) => Box::new(client),
            Err(e) => {
                eprintln!("error: {}", e);
                return ExitCode::from(1);
            }
        }
    };

    let backup_display = args.backup_path.display().to_string();
    let env = MockEnvironment::default().with_oem_revert(args.mock_revert);
    let mut harness = Harness::new(manifest, env, args.backup_path);
    let mut ui = TerminalUi::new(args.preview, args.auto_approve);
    let outcome = harness.run(llm.as_ref(), &mut ui);

    println!("\n============================================================");
    println!("Final state: {}", outcome.final_state);
    println!("Steps used:  {}/{}", outcome.steps_used, harness.max_steps);
    println!(
        "Backup:      {}",
        if outcome.backup_written {
            format!("written ({})", backup_display)
        } else {
            "not written".to_string()
        }
    );
    println!("Summary:     {}", outcome.message);
    println!("============================================================");

    match outcome.final_state {
        State::Done => ExitCode::SUCCESS,
        State::RolledBack | State::Escalated => ExitCode::from(2),
        _ => ExitCode::from(1),
    }
}

fn live_diagnose_system_prompt() -> &'static str {
    "You are a read-only desktop hardware/power troubleshooting assistant.\n\
You have NO tools and NO write actions available. Do NOT ask to execute commands directly.\n\
All PII and secrets in the telemetry have been redacted with placeholders like <USER_1>, <HOST_1>, <IP_1>, <EMAIL_1>, <SID_1>, <MAC_1>, <SERIAL_1>, and [REDACTED_SECRET].\n\
Analyze ONLY the provided telemetry snapshot and obey these grounding rules:\n\
- Check `time_created` timestamps before characterizing event frequency. A few Kernel-Power Event ID 105 ('Power source change') entries spread across hours or days are normal laptop plug/unplug usage, NOT a fault; only flag power-source flapping when multiple Event ID 105 entries occur within seconds or a few minutes.\n\
- Do NOT speculate about loose cables, failing batteries, or stopped vendor services unless the telemetry directly shows an anomaly (e.g., stopped services are only a likely root cause if they conflict with an active problem or reported symptom).\n\
- If the telemetry looks normal for the current power source, say so clearly and set confidence accordingly.\n\
Respond with EXACTLY ONE valid JSON object (no markdown fences, no extra prose) matching:\n\
{\n\
  \"confidence\": \"low | medium | high\",\n\
  \"summary\": \"Brief one-sentence overall assessment\",\n\
  \"likely_root_causes\": [\"Root cause(s) grounded strictly in the provided telemetry\"],\n\
  \"safe_next_checks\": [\"Safe read-only checks the user can perform\"],\n\
  \"user_recommendations\": [\"Clear user-facing recommendations\"]\n\
}"
}
/// Builds a strictly read-only outbound `LlmRequest` (no `write_action` tools)
/// and runs two redaction passes (initial sanitize + outbound double-check).
pub(crate) fn build_live_diagnose_request(
    raw: &Value,
    redactor: &mut Redactor,
) -> (LlmRequest, RedactionSummary, RedactionSummary) {
    let (sanitized, first_summary) = redactor.redact_json(raw);
    let (double_checked, outbound_summary) = redactor.redact_json(&sanitized);

    let request = LlmRequest {
        app_name: "Laptop Power Switcher".to_string(),
        step: 1,
        max_steps: 1,
        system_instructions: live_diagnose_system_prompt().to_string(),
        tools: Vec::new(),
        observations: vec![Observation {
            step: 0,
            kind: "live_probe_snapshot".to_string(),
            tool_name: Some("get_power_environment".to_string()),
            payload: double_checked,
        }],
    };

    (request, first_summary, outbound_summary)
}

fn run_live_diagnose(preview: bool) -> ExitCode {
    println!("============================================================");
    println!("AI Troubleshooter Sidecar Prototype");
    println!("Mode:           LIVE DIAGNOSE (read-only, no write actions)");
    println!("============================================================");

    let config = match HttpLlmConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {}", e);
            return ExitCode::from(1);
        }
    };

    let cache_path = PathBuf::from("model_profile.json");
    if let Some(profile) = model_probe::load_cached_profile(&config, &cache_path) {
        println!(
            "  Cached profile: {} / {} (ok={}, valid_json={}, recommended_max_tokens={:?})",
            profile.provider,
            profile.model,
            profile.ok,
            profile.valid_json,
            profile.recommended_max_tokens
        );
    }

    // Step 1: Real non-Admin read-only Windows probe.
    let raw = match windows_probe::run_get_power_environment() {
        Ok(data) => data,
        Err(e) => {
            eprintln!("error: {}", e);
            return ExitCode::from(1);
        }
    };

    // Steps 2 & 3: Redact raw probe output and double-check outbound payload.
    let mut redactor = Redactor::new();
    let (request, probe_summary, outbound_summary) = build_live_diagnose_request(&raw, &mut redactor);
    println!(
        "  Privacy (live probe output):       {}",
        probe_summary.format_summary()
    );
    println!(
        "  Privacy (outbound payload check):  {}",
        outbound_summary.format_summary()
    );

    if preview {
        println!("  ┌─ Sanitized Outbound Payload ───────────────────────────────");
        match serde_json::to_string_pretty(&request) {
            Ok(pretty) => {
                for line in pretty.lines() {
                    println!("  │ {}", line);
                }
            }
            Err(e) => println!("  │ (failed to serialize payload: {})", e),
        }
        println!("  └────────────────────────────────────────────────────────────");
    }

    // Step 4: Call configured LLM client (read-only, no tools registered).
    let model_name = config.model.clone();
    let provider_name = config.provider.as_str().to_string();
    let config_for_scrub = config.clone();
    let client = HttpLlmClient::new(config);
    let completion = match client.complete_raw(&request) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {}", e);
            return ExitCode::from(1);
        }
    };

    let scrubbed_text = config_for_scrub.scrub_error(&completion.text);
    let report = match llm::parse_diagnosis_response(&scrubbed_text) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {}", e);
            return ExitCode::from(1);
        }
    };

    // Step 5: Print diagnosis clearly and exit.
    print_live_diagnose_report(
        &model_name,
        &provider_name,
        &report,
        completion.usage.prompt_tokens,
        completion.usage.completion_tokens,
        completion.usage.reasoning_tokens,
    );
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn live_diagnose_payload_redacts_secrets_and_has_no_write_actions() {
        let raw = json!({
            "power_source": "Battery",
            "current_refresh_rate_hz": 165,
            "hostname": "LAPTOP-ASUS4060",
            "config_path": "C:\\Users\\arjun\\AppData\\Local\\LaptopPowerSwitcher\\state.json",
            "local_ip": "192.168.1.42",
            "note": "GROQ_KEY=gsk_super_secret_12345",
            "gpus": [{
                "name": "NVIDIA GeForce RTX 3050 Ti Laptop GPU",
                "driver_version": "32.0.16.2140",
                "pnp_device_id": "PCI\\VEN_10DE&DEV_25A0&SUBSYS_13EC1043",
                "current_refresh_rate_hz": 165
            }]
        });

        let mut redactor = Redactor::new();
        let (req, first, second) = build_live_diagnose_request(&raw, &mut redactor);

        assert!(first.total() > 0);
        assert_eq!(second.total(), 0);
        assert!(req.tools.is_empty());

        let serialized = serde_json::to_string(&req).unwrap();
        assert!(!serialized.contains("arjun"));
        assert!(!serialized.contains("LAPTOP-ASUS4060"));
        assert!(!serialized.contains("192.168.1.42"));
        assert!(!serialized.contains("gsk_super_secret_12345"));
        assert!(!serialized.contains("\"write_action\""));
        assert!(serialized.contains("PCI\\\\VEN_10DE&DEV_25A0&SUBSYS_13EC1043"));
        assert!(req.system_instructions.to_ascii_lowercase().contains("json"));
        assert!(req.system_instructions.contains("likely_root_causes"));
        assert!(req.system_instructions.contains("confidence"));
        assert!(req.system_instructions.contains("safe_next_checks"));
    }
}
