mod cli;
mod llm;
mod manifest;
mod mock_tools;
mod redactor;
mod state_machine;

use cli::TerminalUi;
use llm::{HttpLlmClient, LlmClient, MockLlmClient};
use manifest::Manifest;
use mock_tools::MockEnvironment;
use state_machine::{Harness, State};
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

struct CliArgs {
    mock: bool,
    mock_revert: bool,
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
  --mock              Use offline MockLlmClient (no API key or credits needed)
  --mock-revert       Same as --mock, plus simulate OEM reverting to 165Hz during VERIFYING
  --manifest <path>   Path to fixer.manifest.json (default: fixer.manifest.json)
  --backup <path>     Path to backup_state.json (default: backup_state.json)
  --preview           Always print the sanitized outbound JSON payload
  --auto-approve      Automatically approve proposed write actions (for smoke tests)
  -h, --help          Show this help text

ENVIRONMENT VARIABLES (when not using --mock):
  TROUBLESHOOTER_PROVIDER  openai (default) or gemini
  TROUBLESHOOTER_API_KEY   API key (or OPENAI_API_KEY / GEMINI_API_KEY)
  TROUBLESHOOTER_MODEL     Optional model name override
  TROUBLESHOOTER_API_URL   Optional endpoint override (OpenAI-compatible/Ollama)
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
