<#
    .SYNOPSIS
        Install WorkBee inside a WSL2 distro from Windows, in one step.

    .DESCRIPTION
        Checks that wsl.exe and a WSL2 distro are present, requires curl and git
        inside the distro, installs WorkBee with the official installer, and verifies
        the result with `workbee --version` (plus `workbee doctor --offline` unless
        -SkipDoctor is given).

        The script never elevates itself, never runs sudo/apt, never edits the
        registry or firewall, and never reads stdin: every failure exits non-zero
        with an actionable message. -NonInteractive additionally fails fast instead
        of printing guidance that expects a human at a terminal.

        All wsl.exe invocations go through Invoke-Wsl, so tests can replace it (or
        point $env:WORKBEE_WSL_EXE at a mock) without a real distro. No
        Invoke-Expression or eval is used anywhere.

    .EXAMPLE
        .\install-wsl.ps1
        .\install-wsl.ps1 -Distro Ubuntu-24.04 -Version v0.3.1
#>
[CmdletBinding()]
param(
    [string]$Distro,
    [string]$Version = "latest",
    [switch]$SkipDoctor,
    [switch]$NonInteractive
)

$ErrorActionPreference = "Stop"

function Get-WslExe {
    if ($env:WORKBEE_WSL_EXE) { return $env:WORKBEE_WSL_EXE }
    $cmd = Get-Command wsl.exe -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    return $null
}

function Invoke-Wsl {
    param([string[]]$Arguments)
    $exe = Get-WslExe
    if (-not $exe) { throw "wsl.exe was not found on PATH." }
    $output = & $exe @Arguments 2>&1
    $code = $LASTEXITCODE
    # wsl.exe prints UTF-16LE text (NUL bytes between characters) when its output is
    # captured; strip the NULs so version checks and messages stay readable.
    $text = (($output | ForEach-Object { "$_" }) -join "`n") -replace "`0", ""
    return @{ Output = $text; ExitCode = $code }
}

function Exit-WithError {
    param([string]$Message, [int]$Code = 1)
    [Console]::Error.WriteLine("install-wsl: $Message")
    exit $Code
}

function Test-IsWindowsPath {
    param([string]$Path)
    return ($Path -match "^[A-Za-z]:\\") -or ($Path -like "\\*")
}

function Test-IsSlowMountPath {
    param([string]$Path)
    return ($Path -match "^/mnt/[A-Za-z]/") -or (Test-IsWindowsPath $Path)
}

function Get-InstallerUrl {
    param([string]$Version)
    if ($Version -eq "latest" -or [string]::IsNullOrWhiteSpace($Version)) {
        return "https://github.com/smile-minecraft/WorkBee/releases/latest/download/workbee-installer.sh"
    }
    $tag = $Version.Trim()
    if (-not $tag.StartsWith("v")) { $tag = "v$tag" }
    if ($tag -notmatch "^v[0-9]+[.][0-9]+[.][0-9]+") {
        throw "Invalid -Version '$Version': expected 'latest' or a version such as v0.3.1."
    }
    return "https://github.com/smile-minecraft/WorkBee/releases/download/$tag/workbee-installer.sh"
}

function Get-DistroVersion {
    param([string]$Name, [string]$ListOutput)
    foreach ($line in ($ListOutput -split "`r?`n")) {
        $trimmed = $line.Trim()
        if ($trimmed -like "$Name*") {
            # `wsl -l -v` rows look like:  * Ubuntu-24.04    Stopped    2
            $parts = @($trimmed -split "\s+" | Where-Object { $_ -ne "" })
            if ($parts.Count -ge 3 -and $parts[0] -eq "*") { return $parts[2] }
            if ($parts.Count -ge 2) { return $parts[1] }
            return $null
        }
    }
    return $null
}

function Resolve-TargetDistro {
    param([string]$Requested, [string]$ListOutput)
    if (-not [string]::IsNullOrWhiteSpace($Requested)) { return $Requested }
    foreach ($line in ($ListOutput -split "`r?`n")) {
        $trimmed = $line.Trim()
        if ($trimmed.StartsWith("*")) {
            $parts = @($trimmed.TrimStart("*").Trim() -split "\s+" | Where-Object { $_ -ne "" })
            if ($parts.Count -ge 1) { return $parts[0] }
        }
    }
    return $null
}

function Warn-IfSlowPath {
    $cwd = (Get-Location).Path
    if (Test-IsSlowMountPath $cwd) {
        Write-Host ""
        Write-Host "Performance note: you are in $cwd, which is on a Windows drive mounted into WSL."
        Write-Host "File access across /mnt/<drive>/ is much slower than the native WSL filesystem."
        Write-Host "For best performance, keep this project and the WorkBee data directory under your WSL home (~/)."
    }
}

function Invoke-WslMain {
    $wslExe = Get-WslExe
    if (-not $wslExe) {
        Exit-WithError "WSL was not found on this machine, so WorkBee cannot be installed yet. Run 'wsl --install' in an elevated PowerShell prompt, restart Windows when asked, then re-run this script."
    }

    $installerUrl = Get-InstallerUrl -Version $Version

    $list = Invoke-Wsl -Arguments @("-l", "-v")
    if ($list.ExitCode -ne 0) {
        Exit-WithError "'wsl -l -v' failed (exit $($list.ExitCode)). $($list.Output)"
    }
    $target = Resolve-TargetDistro -Requested $Distro -ListOutput $list.Output
    if (-not $target) {
        Exit-WithError "No WSL distro was found. Install one first (for example: wsl --install -d Ubuntu-24.04), then re-run this script."
    }
    $distroVersion = Get-DistroVersion -Name $target -ListOutput $list.Output
    if ($distroVersion -eq "1") {
        Exit-WithError "Distro '$target' is running on WSL1, which WorkBee does not support. Upgrade it with: wsl --set-version $target 2"
    }
    if ($distroVersion -ne "2") {
        Exit-WithError "Could not confirm that distro '$target' uses WSL2 from 'wsl -l -v'. Contents:`n$($list.Output)"
    }

    $probeArgs = @()
    if ($target) { $probeArgs += @("-d", $target) }
    $missing = @()
    foreach ($tool in @("curl", "git")) {
        $probe = Invoke-Wsl -Arguments ($probeArgs + @("--", "sh", "-c", "command -v $tool"))
        if ($probe.ExitCode -ne 0 -or [string]::IsNullOrWhiteSpace($probe.Output)) { $missing += $tool }
    }
    if ($missing.Count -gt 0) {
        $names = $missing -join ", "
        Exit-WithError "Missing prerequisite(s) inside distro '$target': $names. Install them yourself, for example: wsl -d $target -- sudo apt-get update && sudo apt-get install $($missing -join ' ') . This script never runs sudo for you."
    }

    $installCmd = "curl --proto '=https' --tlsv1.2 -LsSf $installerUrl | sh"
    $installArgs = @()
    if ($target) { $installArgs += @("-d", $target) }
    $installArgs += @("--", "bash", "-lc", $installCmd)
    $install = Invoke-Wsl -Arguments $installArgs
    if ($install.ExitCode -ne 0) {
        Exit-WithError "The WorkBee installer failed inside distro '$target' (exit $($install.ExitCode)). Output:`n$($install.Output)"
    }
    if ($install.Output) { Write-Host $install.Output }

    # The installer puts the binary in $HOME/.cargo/bin, which a fresh non-interactive
    # shell may not have on PATH yet, so verification uses the absolute path.
    $verifyArgs = @()
    if ($target) { $verifyArgs += @("-d", $target) }
    $versionProbe = Invoke-Wsl -Arguments ($verifyArgs + @("--", "bash", "-lc", "`$HOME/.cargo/bin/workbee --version"))
    if ($versionProbe.ExitCode -ne 0) {
        Exit-WithError "'workbee --version' failed after install (exit $($versionProbe.ExitCode)). Output:`n$($versionProbe.Output)"
    }
    Write-Host "Installed inside WSL distro '$target': $($versionProbe.Output.Trim())"

    if (-not $SkipDoctor) {
        $doctor = Invoke-Wsl -Arguments ($verifyArgs + @("--", "bash", "-lc", "`$HOME/.cargo/bin/workbee doctor --offline"))
        if ($doctor.ExitCode -ne 0) {
            Exit-WithError "'workbee doctor --offline' reported problems (exit $($doctor.ExitCode)). Output:`n$($doctor.Output)"
        }
        if ($doctor.Output) { Write-Host $doctor.Output }
    }

    Warn-IfSlowPath

    Write-Host ""
    Write-Host "WorkBee is installed in WSL distro '$target'. Next step: print the bridge config for your Windows-side agent:"
    Write-Host "  wsl -d $target -- `$HOME/.cargo/bin/workbee connect --wsl $target"
    exit 0
}

if ($NonInteractive) {
    # Fail fast without ever touching stdin: nothing below prompts, so this only
    # documents the contract for callers that script the install.
    Write-Verbose "install-wsl: running non-interactively (stdin is never read)"
}

Invoke-WslMain
