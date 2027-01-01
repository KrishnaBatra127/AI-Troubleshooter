param(
    [switch]$Release
)

$ErrorActionPreference = "Stop"

$Profile = if ($Release) { "release" } else { "debug" }
$RepoRoot = Split-Path -Parent $PSScriptRoot
$BinaryPath = Join-Path $RepoRoot "target\$Profile\ai-troubleshooter.exe"
$CargoTomlPath = Join-Path $RepoRoot "Cargo.toml"
$Failed = $false

function Write-Pass([string]$Message) {
    Write-Host "[PASS] $Message" -ForegroundColor Green
}

function Write-Fail([string]$Message) {
    Write-Host "[FAIL] $Message" -ForegroundColor Red
    $script:Failed = $true
}

function Write-Skip([string]$Message) {
    Write-Host "[SKIP] $Message" -ForegroundColor Yellow
}

function Resolve-Cargo {
    $cmd = Get-Command cargo -ErrorAction SilentlyContinue
    if ($cmd) {
        return $cmd.Source
    }
    $fallback = Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe"
    if (Test-Path $fallback) {
        return $fallback
    }
    throw "cargo executable not found in PATH or $fallback"
}

function Get-CrateVersion([string]$TomlPath) {
    $content = Get-Content -Raw -Path $TomlPath
    if ($content -match '(?m)^version\s*=\s*"([^"]+)"') {
        return $Matches[1]
    }
    throw "Could not parse package version from $TomlPath"
}

Push-Location $RepoRoot
try {
    $Cargo = Resolve-Cargo
    $ExpectedVersion = Get-CrateVersion $CargoTomlPath
    Write-Host "Running read-only smoke tests for ai-troubleshooter v$ExpectedVersion ($Profile build)..."

    # Check 1: Unit tests & binary build
    Write-Host "`n--- Check 1: Unit tests & $Profile build ---"
    $prevPref = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        & $Cargo test --offline
        $testExit = $LASTEXITCODE
        if ($testExit -eq 0) {
            if ($Release) {
                & $Cargo build --release --offline
            } else {
                & $Cargo build --offline
            }
            $buildExit = $LASTEXITCODE
        } else {
            $buildExit = -1
        }
    } finally {
        $ErrorActionPreference = $prevPref
    }

    $buildCmd = if ($Release) { "cargo build --release --offline" } else { "cargo build --offline" }
    if ($testExit -eq 0 -and $buildExit -eq 0 -and (Test-Path $BinaryPath)) {
        Write-Pass "cargo test --offline and $buildCmd succeeded ($Profile, exit 0)."
    } else {
        Write-Fail "Build/tests failed (profile=$Profile, test exit=$testExit, build exit=$buildExit)."
        exit 1
    }

    # Check 2: CLI --live-diagnose --preview (read-only)
    Write-Host "`n--- Check 2: CLI --live-diagnose --preview ---"
    $HasKey = (-not [string]::IsNullOrWhiteSpace($env:TROUBLESHOOTER_API_KEY)) `
        -or (-not [string]::IsNullOrWhiteSpace($env:OPENAI_API_KEY)) `
        -or (($env:TROUBLESHOOTER_PROVIDER -eq "gemini") -and (-not [string]::IsNullOrWhiteSpace($env:GEMINI_API_KEY)))

    $prevPref = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $diagLines = & $BinaryPath --live-diagnose --preview 2>&1
        $diagExit = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prevPref
    }
    $diagOutput = ($diagLines | ForEach-Object { $_.ToString() }) -join "`n"

    if ($HasKey) {
        if ($diagExit -eq 0 -and $diagOutput -match "LIVE DIAGNOSE" -and $diagOutput -match "Diagnosis") {
            Write-Pass "CLI --live-diagnose --preview succeeded ($Profile, exit 0) and printed diagnosis."
        } else {
            Write-Fail "CLI --live-diagnose --preview failed ($Profile, exit $diagExit) or missed expected headings."
        }
    } else {
        Write-Skip "No API key configured (TROUBLESHOOTER_API_KEY / OPENAI_API_KEY not set); skipping live LLM call."
        if ($diagExit -eq 1 -and $diagOutput -match "missing API key") {
            Write-Pass "CLI --live-diagnose failed gracefully without API key ($Profile, exit 1, 'missing API key' message)."
        } else {
            Write-Fail "Expected exit 1 with 'missing API key' message when unconfigured ($Profile, got exit $diagExit)."
        }
    }

    # Check 3: MCP stdio live_diagnose (mock: true)
    Write-Host "`n--- Check 3: MCP stdio live_diagnose (mock: true) ---"
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $BinaryPath
    $psi.Arguments = "--mcp"
    $psi.WorkingDirectory = $RepoRoot
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true

    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    [void]$proc.Start()

    try {
        $proc.StandardInput.WriteLine('{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}')
        $proc.StandardInput.WriteLine('{"jsonrpc":"2.0","method":"notifications/initialized"}')
        $proc.StandardInput.WriteLine('{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"live_diagnose","arguments":{"mock":true}}}')
        $proc.StandardInput.Flush()
        $proc.StandardInput.Close()

        # Drain stdout and stderr to avoid pipe buffer deadlocks.
        $stdoutTask = $proc.StandardOutput.ReadToEndAsync()
        $stderrTask = $proc.StandardError.ReadToEndAsync()
        if (-not $proc.WaitForExit(30000)) {
            $proc.Kill()
            throw "MCP server process timed out after 30s."
        }
        $mcpStdout = $stdoutTask.Result
        $mcpStderr = $stderrTask.Result
        $mcpExit = $proc.ExitCode
    } finally {
        $proc.Dispose()
    }

    $stdoutLines = @($mcpStdout -split "\r?\n" | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
    if ($mcpExit -ne 0) {
        Write-Fail "MCP server exited with code $mcpExit. stderr: $mcpStderr"
    } elseif ($stdoutLines.Count -ne 2) {
        Write-Fail "Expected exactly 2 JSON-RPC lines on MCP stdout, got $($stdoutLines.Count)."
    } else {
        try {
            $resp1 = $stdoutLines[0] | ConvertFrom-Json
            $resp2 = $stdoutLines[1] | ConvertFrom-Json

            $okInit = ($resp1.jsonrpc -eq "2.0") `
                -and ($resp1.id -eq 1) `
                -and ($resp1.result.serverInfo.version -eq $ExpectedVersion)

            $toolIsError = ($null -ne $resp2.result.isError) -and ($resp2.result.isError -eq $true)
            $contentText = $resp2.result.content[0].text
            $payload = $contentText | ConvertFrom-Json

            $hasFields = ($null -ne $payload.redaction_summary) `
                -and ($null -ne $payload.confidence) `
                -and ($null -ne $payload.summary)
            $noApproval = ($contentText -notmatch "awaiting_approval")

            if ($okInit -and ($resp2.jsonrpc -eq "2.0") -and ($resp2.id -eq 2) -and (-not $toolIsError) -and $hasFields -and $noApproval) {
                Write-Pass "MCP stdio handshake (v$ExpectedVersion, $Profile) and live_diagnose (mock: true) verified."
            } else {
                Write-Fail "MCP response validation failed ($Profile, okInit=$okInit, isError=$toolIsError, hasFields=$hasFields, noApproval=$noApproval)."
            }
        } catch {
            Write-Fail "Failed to parse MCP JSON-RPC stdout: $($_.Exception.Message)"
        }
    }

    if ($Failed) {
        Write-Host "`nSmoke test finished with FAILURES." -ForegroundColor Red
        exit 1
    }

    Write-Host "`nAll read-only smoke test checks completed cleanly ($Profile build)." -ForegroundColor Green
    exit 0
} finally {
    Pop-Location
}
