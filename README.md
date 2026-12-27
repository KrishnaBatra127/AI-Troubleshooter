# AI Troubleshooter Harness (Prototype)

A minimal, single-binary Rust prototype for an embeddable, cloud-first AI troubleshooting sidecar designed for desktop software products — demonstrated with a simulated **Laptop Power Switcher** target (ASUS laptop where `ArmouryCrateControlInterface` overrides the display refresh rate to `165Hz` on battery instead of `60Hz`).

No real Windows Admin or PowerShell commands are executed in this prototype.

## File Tree

```text
.
├── Cargo.toml
├── fixer.manifest.json
├── README.md
└── src/
    ├── main.rs           # Entry point and CLI flag parsing
    ├── manifest.rs       # Loads and validates fixer.manifest.json invariants
    ├── redactor.rs       # Deterministic, session-scoped PII/secret sanitizer
    ├── mock_tools.rs     # Simulated Laptop Power Switcher environment & tools
    ├── llm.rs            # LlmClient trait, MockLlmClient, and HttpLlmClient
    ├── state_machine.rs  # Bounded troubleshooting loop + guardrails + backup flush
    └── cli.rs            # Terminal UI (redaction summary, preview, approval card)
```

## Core Safety & Privacy Features

- **Manifest invariants (`src/manifest.rs`)**:
  - `read_only` tools must have `risk_level: "none"` and `requires_admin: false`.
  - `write_action` tools must have `risk_level` in `low | medium | high`, plus both `undo` (`strategy`: `command | backup_file | none`) and `verify_sensor` (`tool_name`, `delay_seconds`).
  - Rejects duplicate tool names, missing undo/sensor targets, and non-`read_only` verification sensors.
- **Deterministic privacy redactor (`src/redactor.rs`)**:
  - Runs after every tool call and again right before sending any payload to the model.
  - Replaces PII/secrets with consistent session-scoped placeholders (`<USER_1>`, `<HOST_1>`, `<IP_1>`, `<EMAIL_1>`, `<SID_1>`, `<MAC_1>`, `<SERIAL_1>`, `[REDACTED_SECRET]`).
  - Preserves hardware diagnostic IDs (`PCI\VEN_10DE&DEV_28E0&SUBSYS_14631043`), GPU names, refresh rates (`165Hz`/`60Hz`), driver versions (`32.0.15.6614`), and Windows Event IDs (`105`, `10016`).
  - Logs counts only (e.g., `Redacted 2 paths, 1 host, 1 IP, 1 email, 1 SID, 1 MAC, 1 serial, 1 secret`).
- **Bounded state machine (`src/state_machine.rs`)**:
  - `DISCOVERING -> THINKING -> AWAITING_APPROVAL -> APPLYING -> VERIFYING -> DONE | ROLLED_BACK | ESCALATED`.
  - Hard `max_steps = 5` limit and a duplicate-action blocker that refuses to run the exact same failing action twice in a row.
  - Writes and flushes (`sync_all()`) `backup_state.json` to disk **before** applying any `write_action`.

## Running the Prototype

### 1. Mock mode (offline, no API key required)

```powershell
cargo run -- --mock
```

Useful flags:

- `--mock-revert` — same as `--mock`, plus simulates `ArmouryCrateControlInterface` silently reverting the refresh rate back to `165Hz` during `VERIFYING`.
- `--preview` — always print the exact sanitized JSON payload before sending.
- `--auto-approve` — automatically approve the proposed fix (for scripted smoke tests).
- `--manifest <path>` — path to a manifest file (default: `fixer.manifest.json`).
- `--backup <path>` — path for the pre-action backup snapshot (default: `backup_state.json`).

Example to inspect the redacted payload end-to-end:

```powershell
cargo run -- --mock --preview
```

Test the OEM revert scenario (verifying `fix_stuck: false`, post-apply `[U]ndo`, and the duplicate-action blocker):

```powershell
cargo run -- --mock-revert
```

At the pre-apply approval card, choose:
- `A` to approve (writes `backup_state.json`, pauses the mock service, waits `2s`, verifies refresh rate).
- `S` to skip (leaves environment unchanged and notifies the model).
- `C` to cancel cleanly before modifying anything.

After a `write_action` is applied and verified, choose:
- `U` to undo / roll back via the manifest's `undo` tool (`resume_vendor_service` -> `ROLLED_BACK`).
- `C` to continue (reaches `DONE` if the fix stuck, or triggers the duplicate-action blocker / `ESCALATED` in `--mock-revert`).

### 2. Real API key mode (cloud LLM)

No API keys are hardcoded. Set environment variables before running without `--mock`.

**OpenAI-compatible endpoint (default):**

```powershell
$env:TROUBLESHOOTER_PROVIDER = "openai"
$env:OPENAI_API_KEY = "your-api-key"
# Optional overrides:
# $env:TROUBLESHOOTER_MODEL = "gpt-4o-mini"
# $env:TROUBLESHOOTER_API_URL = "https://api.openai.com/v1/chat/completions"

cargo run -- --preview
```

**Gemini endpoint:**

```powershell
$env:TROUBLESHOOTER_PROVIDER = "gemini"
$env:GEMINI_API_KEY = "your-gemini-api-key"
# Optional override:
# $env:TROUBLESHOOTER_MODEL = "gemini-2.5-flash"

cargo run -- --preview
```

You can also use `TROUBLESHOOTER_API_KEY` for either provider.

## Running Tests

```powershell
cargo test
```
