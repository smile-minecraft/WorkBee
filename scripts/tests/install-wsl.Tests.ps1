# Pure-PowerShell tests for scripts/install-wsl.ps1 (no Pester dependency).
#
# Each scenario runs the real installer control flow in a child pwsh process
# against a scripted fake wsl.exe. The child dot-sources the installer in
# library mode ($env:WORKBEE_INSTALL_WSL_NO_MAIN=1) and only then replaces
# Invoke-Wsl / Get-WslExe with mocks driven by a scenario JSON file, so the
# mocks are never overwritten by the installer's own definitions and the real
# wsl.exe is never invoked. The child gets an empty stdin file and a hard
# timeout, so any accidental stdin read fails the case instead of hanging CI.
# Every mock call's argument array is appended to a log file (one JSON array
# per line) so cases can assert exactly what would have run inside the distro.

$ErrorActionPreference = "Stop"

function Assert-Contains {
    param([string]$Text, [string]$Needle, [string]$What)
    if ($Text -notmatch [regex]::Escape($Needle)) {
        throw "ASSERT FAILED ($What): expected output to contain '$Needle'. Output:`n$Text"
    }
}

function Assert-NotContains {
    param([string]$Text, [string]$Needle, [string]$What)
    if ($Text -match [regex]::Escape($Needle)) {
        throw "ASSERT FAILED ($What): expected output NOT to contain '$Needle'. Output:`n$Text"
    }
}

function ConvertTo-PsSingleQuoted {
    param([AllowNull()][string]$Value)
    if ($null -eq $Value) { $Value = "" }
    return "'" + $Value.Replace("'", "''") + "'"
}

$script:HarnessTemplate = @'
$ErrorActionPreference = 'Stop'
$env:WORKBEE_INSTALL_WSL_NO_MAIN = '1'
. __INSTALLER__

$script:FakeScenario = Get-Content -Path $env:WORKBEE_FAKE_WSL_SCENARIO -Raw | ConvertFrom-Json
$script:FakeLog = $env:WORKBEE_FAKE_WSL_LOG

function Get-WslExe {
    if ($script:FakeScenario.wslExePresent) { return 'mock-wsl.exe' }
    return $null
}

function Invoke-Wsl {
    param([string[]]$Arguments)
    (ConvertTo-Json -InputObject $Arguments -Compress) | Out-File -FilePath $script:FakeLog -Append -Encoding UTF8
    $joined = $Arguments -join ' '
    $s = $script:FakeScenario
    if ($joined -like '*-l -v*') { return @{ Output = [string]$s.listOutput; ExitCode = 0 } }
    if ($joined -like '*command -v curl*') {
        if (@($s.missingTools) -contains 'curl') { return @{ Output = ''; ExitCode = 1 } }
        return @{ Output = '/usr/bin/curl'; ExitCode = 0 }
    }
    if ($joined -like '*command -v git*') {
        if (@($s.missingTools) -contains 'git') { return @{ Output = ''; ExitCode = 1 } }
        return @{ Output = '/usr/bin/git'; ExitCode = 0 }
    }
    if ($joined -like '*WORKBEE_INSTALL_DIR*') { return @{ Output = [string]$s.workbeePath; ExitCode = 0 } }
    if ($joined -like '*curl --proto*') { return @{ Output = 'installed'; ExitCode = 0 } }
    if ($joined -like '*--version*') { return @{ Output = [string]$s.versionOutput; ExitCode = 0 } }
    if ($joined -like '*doctor --offline*') { return @{ Output = [string]$s.doctorOutput; ExitCode = 0 } }
    throw "unexpected mock wsl arguments: $joined"
}

$Distro = __DISTRO__
$Version = __VERSION__
$SkipDoctor = __SKIPDOCTOR__
$NonInteractive = __NONINTERACTIVE__
Invoke-WslMain
'@

function Invoke-Case {
    param(
        [string]$Name,
        [hashtable]$Scenario,
        [string]$Distro = "",
        [string]$Version = "latest",
        [switch]$SkipDoctor,
        [switch]$NonInteractive,
        [int]$TimeoutSeconds = 30
    )
    $installer = (Resolve-Path (Join-Path $PSScriptRoot "..\install-wsl.ps1")).Path
    $workDir = Join-Path ([System.IO.Path]::GetTempPath()) ("workbee-case-" + $Name + "-" + [guid]::NewGuid().ToString("N").Substring(0, 8))
    New-Item -ItemType Directory -Force -Path $workDir | Out-Null

    $scenarioObj = @{
        listOutput    = [string]$Scenario.ListOutput
        missingTools  = @($Scenario.MissingTools)
        workbeePath   = [string]$Scenario.WorkbeePath
        versionOutput = [string]$Scenario.VersionOutput
        doctorOutput  = [string]$Scenario.DoctorOutput
        wslExePresent = [bool]$Scenario.WslExePresent
    }
    $scenarioPath = Join-Path $workDir "scenario.json"
    ($scenarioObj | ConvertTo-Json -Compress) | Set-Content -Path $scenarioPath -Encoding UTF8

    $logPath = Join-Path $workDir "wsl-calls.log"
    $harness = Join-Path $workDir "harness.ps1"
    $harnessText = $script:HarnessTemplate.
        Replace("__INSTALLER__", (ConvertTo-PsSingleQuoted $installer)).
        Replace("__DISTRO__", (ConvertTo-PsSingleQuoted $Distro)).
        Replace("__VERSION__", (ConvertTo-PsSingleQuoted $Version)).
        Replace("__SKIPDOCTOR__", $(if ($SkipDoctor) { '$true' } else { '$false' })).
        Replace("__NONINTERACTIVE__", $(if ($NonInteractive) { '$true' } else { '$false' }))
    Set-Content -Path $harness -Value $harnessText -Encoding UTF8

    $stdinFile = Join-Path $workDir "stdin.txt"
    $stdoutFile = Join-Path $workDir "stdout.txt"
    $stderrFile = Join-Path $workDir "stderr.txt"
    New-Item -ItemType File -Force -Path $stdinFile | Out-Null

    $prevScenario = [Environment]::GetEnvironmentVariable("WORKBEE_FAKE_WSL_SCENARIO")
    $prevLog = [Environment]::GetEnvironmentVariable("WORKBEE_FAKE_WSL_LOG")
    try {
        [Environment]::SetEnvironmentVariable("WORKBEE_FAKE_WSL_SCENARIO", $scenarioPath)
        [Environment]::SetEnvironmentVariable("WORKBEE_FAKE_WSL_LOG", $logPath)
        $pwsh = (Get-Command pwsh -ErrorAction Stop).Source
        $proc = Start-Process -FilePath $pwsh -ArgumentList @("-NoProfile", "-File", $harness) -PassThru -NoNewWindow -RedirectStandardInput $stdinFile -RedirectStandardOutput $stdoutFile -RedirectStandardError $stderrFile
        if (-not $proc.WaitForExit($TimeoutSeconds * 1000)) {
            $proc.Kill()
            throw "ASSERT FAILED ($Name): timed out after $TimeoutSeconds`ss (possible stdin read)"
        }
        $stdout = Get-Content $stdoutFile -Raw -ErrorAction SilentlyContinue
        $stderr = Get-Content $stderrFile -Raw -ErrorAction SilentlyContinue
        $calls = ""
        if (Test-Path $logPath) { $calls = Get-Content $logPath -Raw }
        return @{ ExitCode = $proc.ExitCode; Stdout = "$stdout"; Stderr = "$stderr"; Calls = "$calls" }
    } finally {
        [Environment]::SetEnvironmentVariable("WORKBEE_FAKE_WSL_SCENARIO", $prevScenario)
        [Environment]::SetEnvironmentVariable("WORKBEE_FAKE_WSL_LOG", $prevLog)
        Remove-Item $workDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

function New-Scenario {
    param(
        [string]$ListOutput,
        [string[]]$MissingTools = @(),
        [string]$WorkbeePath = "/home/tester/.cargo/bin/workbee",
        [string]$VersionOutput = "workbee 0.3.1",
        [string]$DoctorOutput = "doctor ok",
        [bool]$WslExePresent = $true
    )
    return @{
        ListOutput    = $ListOutput
        MissingTools  = $MissingTools
        WorkbeePath   = $WorkbeePath
        VersionOutput = $VersionOutput
        DoctorOutput  = $DoctorOutput
        WslExePresent = $WslExePresent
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

$ListDefaultWsl2 = "  * Ubuntu-24.04    Running    2`n    Ubuntu-22.04    Stopped    2"
$ListWsl1 = "  * Ubuntu-24.04    Stopped    1"
$ListWithSpacedDistro = "  * Ubuntu-24.04    Running    2`n    My Distro    Stopped    2"

Run-Case "wsl-missing-blocks-with-guidance" {
    $r = Invoke-Case -Name "no-wsl" -Scenario (New-Scenario -ListOutput $ListDefaultWsl2 -WslExePresent $false)
    if ($r.ExitCode -eq 0) { throw "expected non-zero exit when wsl.exe is missing" }
    Assert-Contains ($r.Stdout + $r.Stderr) "wsl --install" "missing wsl.exe guidance"
}

Run-Case "wsl1-is-blocked-with-upgrade-command" {
    $r = Invoke-Case -Name "wsl1" -Scenario (New-Scenario -ListOutput $ListWsl1)
    if ($r.ExitCode -eq 0) { throw "expected non-zero exit for a WSL1 distro" }
    Assert-Contains ($r.Stdout + $r.Stderr) "wsl --set-version Ubuntu-24.04 2" "WSL1 upgrade hint"
    Assert-NotContains $r.Calls "curl --proto" "no install attempt against a WSL1 distro"
}

Run-Case "happy-path-installs-and-verifies" {
    $r = Invoke-Case -Name "ok" -Scenario (New-Scenario -ListOutput $ListDefaultWsl2)
    if ($r.ExitCode -ne 0) { throw "expected success, got exit $($r.ExitCode): $($r.Stdout) $($r.Stderr)" }
    Assert-Contains $r.Stdout "workbee 0.3.1" "version verification"
    Assert-Contains $r.Stdout "doctor ok" "doctor run"
    Assert-Contains $r.Stdout "connect --wsl" "next-step hint"
    Assert-Contains $r.Calls '"/home/tester/.cargo/bin/workbee"' "verification uses the resolved absolute path"
    Assert-Contains $r.Calls '"--version"' "version probe is a direct argv call"
}

Run-Case "custom-cargo-home-path-is-resolved-in-distro" {
    $r = Invoke-Case -Name "cargo-home" -Scenario (New-Scenario -ListOutput $ListDefaultWsl2 -WorkbeePath "/opt/custom/cargo/bin/workbee")
    if ($r.ExitCode -ne 0) { throw "expected success, got exit $($r.ExitCode): $($r.Stdout) $($r.Stderr)" }
    Assert-Contains $r.Calls '"/opt/custom/cargo/bin/workbee"' "CARGO_HOME install path is used, not a hard-coded ~/.cargo"
    Assert-Contains $r.Stdout "/opt/custom/cargo/bin/workbee" "next-step hint uses the resolved path"
}

Run-Case "spaced-distro-name-is-selected-exactly" {
    $r = Invoke-Case -Name "spaced" -Scenario (New-Scenario -ListOutput $ListWithSpacedDistro) -Distro "My Distro"
    if ($r.ExitCode -ne 0) { throw "expected success, got exit $($r.ExitCode): $($r.Stdout) $($r.Stderr)" }
    Assert-Contains $r.Calls '"My Distro"' "distro name with a space is passed as one argv value"
    Assert-Contains $r.Stdout "My Distro" "success message names the spaced distro"
}

Run-Case "distro-prefix-does-not-match-a-longer-name" {
    $r = Invoke-Case -Name "prefix" -Scenario (New-Scenario -ListOutput $ListDefaultWsl2) -Distro "Ubuntu"
    if ($r.ExitCode -eq 0) { throw "expected non-zero exit: 'Ubuntu' must not match 'Ubuntu-24.04'" }
    Assert-Contains ($r.Stdout + $r.Stderr) "Distro 'Ubuntu' was not found" "exact-match failure message"
    Assert-NotContains $r.Calls "curl --proto" "no install attempted against the wrong distro"
}

Run-Case "missing-curl-inside-distro-blocks-install" {
    $r = Invoke-Case -Name "no-curl" -Scenario (New-Scenario -ListOutput $ListDefaultWsl2 -MissingTools @("curl"))
    if ($r.ExitCode -eq 0) { throw "expected non-zero exit when curl is missing in the distro" }
    Assert-Contains ($r.Stdout + $r.Stderr) "Missing prerequisite" "missing prerequisite message"
    Assert-Contains ($r.Stdout + $r.Stderr) "curl" "missing tool is named"
    Assert-NotContains $r.Calls "curl --proto" "installer is not downloaded without curl"
}

Run-Case "noninteractive-never-reads-stdin" {
    $r = Invoke-Case -Name "okni" -Scenario (New-Scenario -ListOutput $ListDefaultWsl2) -NonInteractive -TimeoutSeconds 15
    if ($r.ExitCode -ne 0) { throw "expected success under -NonInteractive, got exit $($r.ExitCode): $($r.Stdout) $($r.Stderr)" }
}

foreach ($payload in @("v0.3.1;id", "v0.3.1|id", 'v0.3.1$(id)', "v0.3.1 && id")) {
    Run-Case "malicious-version-rejected-$payload" {
        $r = Invoke-Case -Name "evil-version" -Scenario (New-Scenario -ListOutput $ListDefaultWsl2) -Version $payload
        if ($r.ExitCode -eq 0) { throw "expected non-zero exit for malicious -Version '$payload'" }
        Assert-Contains ($r.Stdout + $r.Stderr) "Invalid -Version" "malicious version message"
        if ($r.Calls.Trim() -ne "") { throw "expected no wsl.exe invocation for malicious -Version, got:`n$($r.Calls)" }
    }
}

Run-Case "wildcard-distro-is-rejected" {
    $r = Invoke-Case -Name "evil-distro" -Scenario (New-Scenario -ListOutput $ListDefaultWsl2) -Distro "Ubuntu*"
    if ($r.ExitCode -eq 0) { throw "expected non-zero exit for a wildcard -Distro" }
    Assert-Contains ($r.Stdout + $r.Stderr) "Invalid -Distro" "wildcard distro message"
    if ($r.Calls.Trim() -ne "") { throw "expected no wsl.exe invocation for a wildcard -Distro, got:`n$($r.Calls)" }
}

if ($failures -gt 0) {
    Write-Host "$failures test case(s) failed"
    exit 1
}
Write-Host "all install-wsl.ps1 test cases passed"
