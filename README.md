```markdown
# AI Troubleshooter Sidecar

A local, read-only-first Rust troubleshooting sidecar for Windows power and GPU telemetry, exposed via CLI and an MCP (`stdio`) JSON-RPC 2.0 bridge.

## Overview

- **Read-only telemetry (`windows_probe`):** Collects non-Admin power source, display refresh rate, GPU/driver info, recent `Kernel-Power` events, and vendor service status.
- **Two-pass privacy redaction (`Redactor`):** Scrubs PII and secrets before any snapshot leaves the machine while preserving hardware identifiers.
- **OpenAI-compatible & Gemini support:** Works with Groq, OpenAI, Gemini, or local OpenAI-compatible endpoints.
- **Version:** `0.3.1` (MCP `serverInfo.version` stays synced with `Cargo.toml` via `env!("CARGO_PKG_VERSION")`).

---

## CLI Modes

| Command | Description |
| :--- | :--- |
| `ai-troubleshooter --live-diagnose` | Runs `windows_probe`, redacts output (two passes), queries the configured LLM with `tools: []` (zero write actions), and prints a structured diagnosis. |
| `ai-troubleshooter --live-diagnose --preview` | Same as above, plus prints the sanitized outbound JSON payload before sending it to the LLM. |
| `ai-troubleshooter --mcp` | Starts the JSON-RPC 2.0 MCP server over `stdio`. Diagnostics and privacy logs go to `stderr`; protocol frames go to `stdout`. |
| `ai-troubleshooter --mock` | Runs the troubleshooting flow using offline mock actions/responses. |
| `ai-troubleshooter --mock-revert` | Runs the offline mock rollback/revert flow. |
| `ai-troubleshooter --live-probe` | Runs only the read-only Windows telemetry probe. |
| `ai-troubleshooter --probe-model` | Probes the configured LLM endpoint/model capabilities and caches `model_profile.json`. |
| `ai-troubleshooter --retest-model` | Retests the configured model and updates `model_profile.json`. |

---

## Environment Variables

| Variable | Required | Default | Purpose |
| :--- | :--- | :--- | :--- |
| `TROUBLESHOOTER_PROVIDER` | No | `openai` | `openai` (OpenAI-compatible) or `gemini`. |
| `TROUBLESHOOTER_API_KEY` | Yes (live) | — | Primary API key. Falls back to `OPENAI_API_KEY` or `GEMINI_API_KEY` depending on provider. |
| `TROUBLESHOOTER_API_URL` | No | Provider default | Endpoint override for OpenAI-compatible gateways (e.g., Groq or Ollama). |
| `TROUBLESHOOTER_MODEL` | No | Provider default | Model name override (e.g., `openai/gpt-oss-120b` on Groq). |

### Quick Start (Groq Example — PowerShell)

```powershell
$env:TROUBLESHOOTER_PROVIDER = "openai"
$env:TROUBLESHOOTER_API_URL  = "https://api.groq.com/openai/v1/chat/completions"
$env:TROUBLESHOOTER_MODEL    = "openai/gpt-oss-120b"
$env:TROUBLESHOOTER_API_KEY  = "your-api-key-here"

cargo run -- --live-diagnose --preview

```

If no API key is configured, `--live-diagnose` exits `1` with a clear `missing API key` error without panicking.

---

## MCP `stdio` Contract

Start the sidecar with `ai-troubleshooter --mcp`. All protocol messages use newline-delimited JSON-RPC 2.0 on `stdin`/`stdout`; `[mcp:*]` logs are written exclusively to `stderr`.

### Handshake

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","clientInfo":{"name":"host-app","version":"0.1.0"},"capabilities":{}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}

```

Returns `serverInfo: { "name": "ai-troubleshooter-sidecar", "version": "0.3.1" }` and `capabilities: { "tools": {} }`.

### Exposed Tools

| Tool | Mode | Notes |
| --- | --- | --- |
| `live_diagnose` | Read-only (synchronous) | Accepts optional `{ "mock": boolean }`. Runs `windows_probe` + two-pass `Redactor`, registers **no** `write_action` tools, does **not** touch `backup_state.json`, and returns immediately without `awaiting_approval`. |
| `get_power_environment` | Read-only | Returns the Windows power/display/GPU snapshot. |
| `probe_model` | Read-only | Checks model compatibility and caches `model_profile.json`. |
| `pause_vendor_service` | Stateful / approval | Vendor service pause workflow (mock-safe). |
| `resume_vendor_service` | Stateful / approval | Vendor service resume/revert workflow (mock-safe). |
| `troubleshoot_start` | Stateful / approval | Starts a guided troubleshooting session. |
| `troubleshoot_respond` | Stateful / approval | Resumes a paused session with user approval/input. |

### Example `live_diagnose` Call

```json
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"live_diagnose","arguments":{"mock":true}}}

```

Response payload (JSON string inside `result.content[0].text`):

```json
{
  "confidence": "low | medium | high",
  "summary": "Brief one-sentence overall assessment",
  "likely_root_causes": [],
  "safe_next_checks": ["..."],
  "user_recommendations": ["..."],
  "redaction_summary": {
    "probe_pass": "No PII or secrets detected",
    "outbound_check": "No PII or secrets detected",
    "total_redacted": 0
  }
}

```

On probe or LLM failure, `tools/call` returns `isError: true` with a descriptive error message instead of crashing the `stdio` loop.

---

## Privacy & Redaction Guarantees

Every outbound telemetry snapshot goes through a **two-pass `Redactor`** (`src/redactor.rs`) — once immediately after `windows_probe` and again on the serialized outbound request payload:

* **Redacted:** Usernames (`<USER_1>`), hostnames (`<HOST_1>`), IPs (`<IP_1>`), emails (`<EMAIL_1>`), SIDs (`<SID_1>`), MAC addresses (`<MAC_1>`), serial numbers (`<SERIAL_1>`), generic `.env` secrets, and bearer/API tokens (`[REDACTED_SECRET]`).
* **Preserved:** Windows hardware and PCI device IDs (e.g., `PCI\VEN_10DE&DEV_25A0...`, `PCI\VEN_8086&DEV_9A60...`), driver versions, refresh rates, and power event metadata.
* **Count-only logging:** CLI and `[mcp:privacy]` logs report only detection counts and status—never raw secret values.
* **Zero write tools in diagnose mode:** Both `--live-diagnose` and MCP `live_diagnose` send `tools: []` and never modify `backup_state.json`.

---

## Verification

Run the read-only PowerShell smoke test (covers `cargo test --offline`, `cargo build --offline`, CLI `--live-diagnose --preview` or missing-key guard, and MCP `stdio` `live_diagnose` with `mock: true`):

```powershell
powershell -ExecutionPolicy Bypass -File scripts/smoke-test.ps1

```