# Pure-PowerShell tests for scripts/install-wsl.ps1 (no Pester dependency).
#
# Each scenario defines a mock Invoke-Wsl, then dot-sources the installer inside a
# child pwsh so the real control flow (including its `exit` calls) runs end to end
# against scripted wsl.exe responses. The child gets an empty stdin file and a
# hard timeout, so any accidental stdin read fails the case instead of hanging CI.

$ErrorActionPreference = "Stop"

function Assert-Contains {
    param([string]$Text, [string]$Needle, [string]$What)
    if ($Text -notmatch [regex]::Escape($Needle)) {
        throw "ASSERT FAILED ($What): expected output to contain '$Needle'. Output:`n$Text"
    }
}

function Invoke-Case {
    param([string]$Name, [string]$Scenario, [string]$ExtraArgs, [int]$TimeoutSeconds = 30)
    $installer = (Resolve-Path (Join-Path $PSScriptRoot "..\install-wsl.ps1")).Path
    $workDir = Join-Path $env:TEMP ("workbee-case-" + $Name + "-" + [guid]::NewGuid().ToString("N").Substring(0, 8))
    New-Item -ItemType Directory -Force -Path $workDir | Out-Null
    $scenarioBody = @()
    if ($Scenario -eq "no-wsl") {
        $scenarioBody = @(
            "function Invoke-Wsl { param([string[]]`$Arguments) throw 'must not be called' }"
            "function Get-WslExe { return `$null }"
        )
    } elseif ($Scenario -eq "wsl1") {
        $scenarioBody = @(
            "function Get-WslExe { return 'mock-wsl.exe' }"
            "function Invoke-Wsl { param([string[]]`$Arguments) return @{ Output = \"  * Ubuntu-24.04    Stopped    1\"; ExitCode = 0 } }"
        )
    } elseif ($Scenario -eq "ok") {
        $scenarioBody = @(
            "function Get-WslExe { return 'mock-wsl.exe' }"
            "function Invoke-Wsl {"
            "    param([string[]]`$Arguments)"
            "    `$joined = `$Arguments -join ' '"
            "    if (`$joined -like 'curl --proto*') { return @{ Output = 'installed'; ExitCode = 0 } }"
            "    if (`$joined -like '*workbee --version*') { return @{ Output = 'workbee 0.3.1'; ExitCode = 0 } }"
            "    if (`$joined -like '*workbee doctor*') { return @{ Output = 'doctor ok'; ExitCode = 0 } }"
            "    if (`$joined -like 'command -v*') { return @{ Output = '/usr/bin/tool'; ExitCode = 0 } }"
            "    return @{ Output = \"  * Ubuntu-24.04    Stopped    2\"; ExitCode = 0 }"
            "}"
        )
    } else {
        throw "unknown scenario $Scenario"
    }
    $harness = Join-Path $workDir "harness.ps1"
    $harnessLines = @("`$ErrorActionPreference = 'Stop'") + $scenarioBody + @(". '$installer' $ExtraArgs")
    Set-Content -Path $harness -Value ($harnessLines -join "`n") -Encoding UTF8
    $stdinFile = Join-Path $workDir "stdin.txt"
    $stdoutFile = Join-Path $workDir "stdout.txt"
    $stderrFile = Join-Path $workDir "stderr.txt"
    New-Item -ItemType File -Force -Path $stdinFile | Out-Null
    try {
        $pwsh = (Get-Command pwsh -ErrorAction Stop).Source
        $proc = Start-Process -FilePath $pwsh -ArgumentList @("-NoProfile", "-File", $harness) -PassThru -NoNewWindow -RedirectStandardInput $stdinFile -RedirectStandardOutput $stdoutFile -RedirectStandardError $stderrFile
        if (-not $proc.WaitForExit($TimeoutSeconds * 1000)) {
            $proc.Kill()
            throw "ASSERT FAILED ($Name): timed out after $TimeoutSeconds`ss (possible stdin read)"
        }
        $stdout = Get-Content $stdoutFile -Raw -ErrorAction SilentlyContinue
        $stderr = Get-Content $stderrFile -Raw -ErrorAction SilentlyContinue
        return @{ ExitCode = $proc.ExitCode; Stdout = "$stdout"; Stderr = "$stderr" }
    } finally {
        Remove-Item $workDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

$failures = 0
function Run-Case {
    param([string]$Name, [scriptblock]$Body)
    try {
        & $Body
        Write-Host "PASS $Name"
    } catch {
        $script:failures++
        Write-Host "FAIL ${Name}: $($_.Exception.Message)"
    }
}

Run-Case "wsl-missing-blocks-with-guidance" {
    $r = Invoke-Case -Name "no-wsl" -Scenario "no-wsl"
    if ($r.ExitCode -eq 0) { throw "expected non-zero exit when wsl.exe is missing" }
    Assert-Contains ($r.Stdout + $r.Stderr) "wsl --install" "missing wsl.exe guidance"
}

Run-Case "wsl1-is-blocked-with-upgrade-command" {
    $r = Invoke-Case -Name "wsl1" -Scenario "wsl1"
    if ($r.ExitCode -eq 0) { throw "expected non-zero exit for a WSL1 distro" }
    Assert-Contains ($r.Stdout + $r.Stderr) "wsl --set-version Ubuntu-24.04 2" "WSL1 upgrade hint"
}

Run-Case "happy-path-installs-and-verifies" {
    $r = Invoke-Case -Name "ok" -Scenario "ok"
    if ($r.ExitCode -ne 0) { throw "expected success, got exit $($r.ExitCode): $($r.Stdout) $($r.Stderr)" }
    Assert-Contains $r.Stdout "workbee 0.3.1" "version verification"
    Assert-Contains $r.Stdout "doctor ok" "doctor run"
    Assert-Contains $r.Stdout "connect --wsl" "next-step hint"
}

Run-Case "noninteractive-never-reads-stdin" {
    $r = Invoke-Case -Name "okni" -Scenario "ok" -ExtraArgs "-NonInteractive" -TimeoutSeconds 15
    if ($r.ExitCode -ne 0) { throw "expected success under -NonInteractive, got exit $($r.ExitCode): $($r.Stdout) $($r.Stderr)" }
}

if ($failures -gt 0) {
    Write-Host "$failures test case(s) failed"
    exit 1
}
Write-Host "all install-wsl.ps1 test cases passed"
