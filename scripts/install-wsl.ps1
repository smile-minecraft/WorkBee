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

        User-supplied values are never interpolated into a shell command string:
        the installer URL reaches the in-distro shell as a positional argument
        (`bash -c ... _ "$url"`), and verification invokes the resolved `workbee`
        binary by absolute path as an argv entry, not through an interactive
        login shell.

        All wsl.exe invocations go through Invoke-Wsl, so tests can point
        $env:WORKBEE_WSL_EXE at a fake executable or dot-source this script in
        library mode ($env:WORKBEE_INSTALL_WSL_NO_MAIN = '1', or dot-sourcing)
        and replace Invoke-Wsl without a real distro. No Invoke-Expression or
        eval is used anywhere.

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
    if ([string]::IsNullOrWhiteSpace($Version)) { $Version = "latest" }
    $v = $Version.Trim()
    if ($v -eq "latest") {
        return "https://github.com/smile-minecraft/WorkBee/releases/latest/download/workbee-installer.sh"
    }
    # Fully anchored allow-list: anything carrying shell metacharacters
    # (`;`, `|`, `&&`, `$(...)`, whitespace, ...) is rejected outright, so a
    # malicious -Version can never become part of a shell command either way.
    if ($v -notmatch '^(latest|v?\d+\.\d+\.\d+(-[0-9A-Za-z.]+)?)$' -or $v -match '\.\.') {
        throw "Invalid -Version '$Version': expected 'latest' or a version such as v0.3.1."
    }
    $tag = $v
    if ($tag.StartsWith("V")) { $tag = "v" + $tag.Substring(1) }
    if (-not $tag.StartsWith("v")) { $tag = "v$tag" }
    return "https://github.com/smile-minecraft/WorkBee/releases/download/$tag/workbee-installer.sh"
}

function Test-ValidDistroName {
    param([AllowNull()][string]$Name)
    if ([string]::IsNullOrWhiteSpace($Name)) { return $false }
    $n = $Name.Trim()
    # Wildcard characters would let `-like` matching guess at a distro, and
    # control characters have no place in an argv value either.
    if ($n -match '[*?\[\]]') { return $false }
    if ($n -match '[\x00-\x1F\x7F]') { return $false }
    return $true
}

function ConvertFrom-WslListOutput {
    param([string]$ListOutput)
    $rows = @()
    foreach ($rawLine in ($ListOutput -split "`r?`n")) {
        # Strip any surviving NULs, then drop the default marker (`*`) and the
        # leading whitespace real `wsl -l -v` output pads its rows with.
        $line = ($rawLine -replace "`0", "").Trim()
        if (-not $line) { continue }
        $isDefault = $line.StartsWith("*")
        if ($isDefault) { $line = $line.Substring(1).Trim() }
        $parts = @($line -split "\s+" | Where-Object { $_ -ne "" })
        if ($parts.Count -lt 3) { continue }
        $version = $parts[$parts.Count - 1]
        # The version column is the trailing numeric field; skipping lines
        # that do not end in a number also filters out any header row.
        if ($version -notmatch '^\d+$') { continue }
        # Distro names may contain spaces, so the name is everything before
        # the last two columns (state, then version).
        $rows += [pscustomobject]@{
            Name      = ($parts[0..($parts.Count - 3)] -join " ")
            State     = $parts[$parts.Count - 2]
            Version   = $version
            IsDefault = $isDefault
        }
    }
    return $rows
}

function Get-DistroVersion {
    param([string]$Name, [string]$ListOutput)
    foreach ($row in (ConvertFrom-WslListOutput -ListOutput $ListOutput)) {
        # Exact (case-insensitive) comparison: `-Distro Ubuntu` must not match
        # a row for `Ubuntu-24.04`, and names containing spaces stay intact.
        if ($row.Name -eq $Name) { return $row.Version }
    }
    return $null
}

function Resolve-TargetDistro {
    param([string]$Requested, [string]$ListOutput)
    $rows = @(ConvertFrom-WslListOutput -ListOutput $ListOutput)
    if (-not [string]::IsNullOrWhiteSpace($Requested)) {
        $wanted = $Requested.Trim()
        foreach ($row in $rows) {
            if ($row.Name -eq $wanted) { return $row.Name }
        }
        return $null
    }
    foreach ($row in $rows) {
        if ($row.IsDefault) { return $row.Name }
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
    if ($NonInteractive) {
        # Fail fast without ever touching stdin: nothing below prompts, so this
        # only documents the contract for callers that script the install.
        Write-Verbose "install-wsl: running non-interactively (stdin is never read)"
    }

    $wslExe = Get-WslExe
    if (-not $wslExe) {
        Exit-WithError "WSL was not found on this machine, so WorkBee cannot be installed yet. Run 'wsl --install' in an elevated PowerShell prompt, restart Windows when asked, then re-run this script."
    }

    try {
        $installerUrl = Get-InstallerUrl -Version $Version
    } catch {
        Exit-WithError $_.Exception.Message
    }

    $requestedDistro = $null
    if (-not [string]::IsNullOrWhiteSpace($Distro)) {
        $requestedDistro = $Distro.Trim()
        if (-not (Test-ValidDistroName $requestedDistro)) {
            Exit-WithError "Invalid -Distro '$Distro': distro names may not contain wildcard characters (* ? [ ]) or control characters."
        }
    }

    $list = Invoke-Wsl -Arguments @("-l", "-v")
    if ($list.ExitCode -ne 0) {
        Exit-WithError "'wsl -l -v' failed (exit $($list.ExitCode)). $($list.Output)"
    }
    $target = Resolve-TargetDistro -Requested $requestedDistro -ListOutput $list.Output
    if (-not $target) {
        if ($requestedDistro) {
            Exit-WithError "Distro '$requestedDistro' was not found in 'wsl -l -v'. Contents:`n$($list.Output)"
        }
        Exit-WithError "No WSL distro was found. Install one first (for example: wsl --install -d Ubuntu-24.04), then re-run this script."
    }
    $distroVersion = Get-DistroVersion -Name $target -ListOutput $list.Output
    if ($distroVersion -eq "1") {
        Exit-WithError "Distro '$target' is running on WSL1, which WorkBee does not support. Upgrade it with: wsl --set-version $target 2"
    }
    if ($distroVersion -ne "2") {
        Exit-WithError "Could not confirm that distro '$target' uses WSL2 from 'wsl -l -v'. Contents:`n$($list.Output)"
    }

    $distroArgs = @("-d", $target)
    $missing = @()
    foreach ($tool in @("curl", "git")) {
        $probe = Invoke-Wsl -Arguments ($distroArgs + @("--", "sh", "-c", "command -v $tool"))
        if ($probe.ExitCode -ne 0 -or [string]::IsNullOrWhiteSpace($probe.Output)) { $missing += $tool }
    }
    if ($missing.Count -gt 0) {
        $names = $missing -join ", "
        Exit-WithError "Missing prerequisite(s) inside distro '$target': $names. Install them yourself, for example: wsl -d $target -- sudo apt-get update && sudo apt-get install $($missing -join ' ') . This script never runs sudo for you."
    }

    # The URL is handed to bash as positional parameter $1, never interpolated
    # into the command string, so even a (hypothetically) hostile version
    # string would arrive as data, not syntax.
    $installScript = 'curl --proto ''=https'' --tlsv1.2 -LsSf "$1" | sh'
    $install = Invoke-Wsl -Arguments ($distroArgs + @("--", "bash", "-c", $installScript, "_", $installerUrl))
    if ($install.ExitCode -ne 0) {
        Exit-WithError "The WorkBee installer failed inside distro '$target' (exit $($install.ExitCode)). Output:`n$($install.Output)"
    }
    if ($install.Output) { Write-Host $install.Output }

    # The installer puts the binary under ${WORKBEE_INSTALL_DIR:-${CARGO_HOME:-$HOME/.cargo}/bin},
    # which a fresh non-interactive shell may not have on PATH yet, so resolve
    # the absolute path in the distro first (non-interactive `sh -c`, never a
    # login shell) and verify by invoking that path directly.
    $pathProbeScript = 'echo "${WORKBEE_INSTALL_DIR:-${CARGO_HOME:-$HOME/.cargo}/bin}/workbee"'
    $pathProbe = Invoke-Wsl -Arguments ($distroArgs + @("--", "sh", "-c", $pathProbeScript))
    $workbeePath = @($pathProbe.Output -split "`r?`n" | ForEach-Object { $_.Trim() } | Where-Object { $_ }) | Select-Object -First 1
    if ($pathProbe.ExitCode -ne 0 -or $workbeePath -notmatch '^/\S+/workbee$') {
        Exit-WithError "Could not resolve the installed workbee path inside distro '$target' (exit $($pathProbe.ExitCode)). Output:`n$($pathProbe.Output)"
    }

    $versionProbe = Invoke-Wsl -Arguments ($distroArgs + @("--", $workbeePath, "--version"))
    if ($versionProbe.ExitCode -ne 0) {
        Exit-WithError "'workbee --version' failed after install (exit $($versionProbe.ExitCode)). Output:`n$($versionProbe.Output)"
    }
    Write-Host "Installed inside WSL distro '$target': $($versionProbe.Output.Trim())"

    if (-not $SkipDoctor) {
        $doctor = Invoke-Wsl -Arguments ($distroArgs + @("--", $workbeePath, "doctor", "--offline"))
        if ($doctor.ExitCode -ne 0) {
            Exit-WithError "'workbee doctor --offline' reported problems (exit $($doctor.ExitCode)). Output:`n$($doctor.Output)"
        }
        if ($doctor.Output) { Write-Host $doctor.Output }
    }

    Warn-IfSlowPath

    $targetDisplay = $target
    if ($target -match '[\s'']') { $targetDisplay = "'$target'" }
    Write-Host ""
    Write-Host "WorkBee is installed in WSL distro '$target'. Next step: print the bridge config for your Windows-side agent:"
    Write-Host "  wsl -d $targetDisplay -- $workbeePath connect --wsl $targetDisplay"
    exit 0
}

# Library mode for tests: dot-sourcing (`. .\install-wsl.ps1`) or setting
# $env:WORKBEE_INSTALL_WSL_NO_MAIN=1 defines the functions without running
# the install, so callers can replace Invoke-Wsl with a mock first.
if ($MyInvocation.InvocationName -ne "." -and $env:WORKBEE_INSTALL_WSL_NO_MAIN -ne "1") {
    Invoke-WslMain
}
