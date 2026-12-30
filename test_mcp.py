import json
import subprocess
import threading

EXE_PATH = r"target\debug\ai-troubleshooter.exe"


def stream_stderr(pipe):
    """Print sidecar debug/redaction logs from stderr in real time."""
    for line in pipe:
        print(f"[STDERR] {line.rstrip()}")


def send(proc, payload):
    """Write one newline-delimited JSON-RPC 2.0 message to stdin."""
    line = json.dumps(payload) + "\n"
    print(f"\n>>> SEND: {line.strip()}")
    proc.stdin.write(line)
    proc.stdin.flush()


def recv(proc):
    """Read one JSON-RPC 2.0 response line from stdout."""
    line = proc.stdout.readline()
    if not line:
        raise RuntimeError("Sidecar closed stdout unexpectedly")
    data = json.loads(line)
    print(f"<<< RECV:\n{json.dumps(data, indent=2)}")
    return data


def main():
    proc = subprocess.Popen(
        [EXE_PATH, "--mcp", "--mock"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        bufsize=1,
    )

    # Read stderr on a background thread so it never blocks stdout
    t = threading.Thread(target=stream_stderr, args=(proc.stderr,), daemon=True)
    t.start()

    try:
        # 1. Initialize handshake
        send(proc, {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "clientInfo": {"name": "python-test-host", "version": "0.1.0"},
                "capabilities": {},
            },
        })
        recv(proc)

        # 2. Send initialized notification (no "id", no response expected)
        send(proc, {
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
        })

        # 3. Discover available tools
        send(proc, {
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
        })
        recv(proc)

        # 4. Start troubleshooting session (pauses at awaiting_approval)
        send(proc, {
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "troubleshoot_start",
                "arguments": {},
            },
        })
        start_resp = recv(proc)

        # Extract the JSON payload from MCP's content[0].text
        text_payload = start_resp["result"]["content"][0]["text"]
        state = json.loads(text_payload)

        if state.get("status") == "awaiting_approval":
            session_id = state["session_id"]
            print(f"\n[HOST APP] Approval required for session: {session_id}")
            print(f"[HOST APP] Action: {state['approval_card']['tool_name']}")

            # 5. Approve the proposed fix and resume to DONE
            send(proc, {
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "troubleshoot_respond",
                    "arguments": {
                        "session_id": session_id,
                        "decision": "approve",
                    },
                },
            })
            recv(proc)
        else:
            print(f"\n[HOST APP] Ended without approval pause: {state.get('status')}")

    finally:
        proc.stdin.close()
        proc.wait(timeout=5)
        print(f"\n[EXIT] Process exited with code {proc.returncode}")


if __name__ == "__main__":
    main()