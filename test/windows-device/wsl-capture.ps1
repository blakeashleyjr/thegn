[CmdletBinding()]
param(
    [Parameter()]
    [string]$OutputDirectory = (Join-Path $PSScriptRoot 'artifacts/wsl-capture'),

    [Parameter()]
    [string]$Distro
)

$ErrorActionPreference = 'Stop'

if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
    throw 'Run this capture on Windows 11 from Windows Terminal with a real ConPTY.'
}

$wsl = Get-Command wsl.exe -ErrorAction Stop
$cmd = Join-Path $env:SystemRoot 'System32/cmd.exe'
$null = New-Item -ItemType Directory -Force -Path $OutputDirectory
$OutputDirectory = (Resolve-Path $OutputDirectory).Path
$notesPath = Join-Path $OutputDirectory 'capture-notes.md'
$script:notes = [System.Collections.Generic.List[string]]::new()

function Add-Note([string]$Text) {
    $script:notes.Add($Text)
}

function Invoke-RawRedirect([string]$Label, [string]$CommandLine) {
    $stdout = Join-Path $OutputDirectory "$Label.bin"
    $stderr = Join-Path $OutputDirectory "$Label.stderr.bin"
    $redirect = "$CommandLine > `"$stdout`" 2> `"$stderr`""
    $process = Start-Process -FilePath $cmd -ArgumentList @('/d', '/s', '/c', $redirect) -Wait -PassThru -NoNewWindow
    Add-Note "- ``$Label``: exit code $($process.ExitCode); raw stdout ``$Label.bin``; stderr ``$Label.stderr.bin``."
    return $process.ExitCode
}

function Invoke-WslRaw([string]$Label, [string]$Arguments) {
    Invoke-RawRedirect $Label "`"$($wsl.Source)`" $Arguments"
}

function Invoke-WslInteractive([string[]]$Arguments) {
    & $wsl.Source @Arguments
}

function Read-Observation([string]$Check, [string]$Prompt) {
    $answer = Read-Host "$Check $Prompt (enter an observation or 'blocked: reason; owner')"
    Add-Note "- **$Check observation:** $answer"
}

$os = Get-CimInstance Win32_OperatingSystem
$ubr = (Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion').UBR
Add-Note '# WSL device capture'
Add-Note "- **Windows:** $($os.Caption), build $($os.BuildNumber), UBR $ubr."
Add-Note "- **Captured at:** $([DateTimeOffset]::Now.ToString('yyyy-MM-dd HH:mm:ss zzz'))."
Add-Note "- **PowerShell:** $($PSVersionTable.PSVersion)."

# C1: cmd.exe performs the redirection so PowerShell never decodes/re-encodes stdout.
$oldUtf8 = $env:WSL_UTF8
try {
    Remove-Item Env:WSL_UTF8 -ErrorAction SilentlyContinue
    Invoke-WslRaw 'c1-list-default' '-l -v' | Out-Null
    Invoke-WslRaw 'c1-status-default' '--status' | Out-Null
    $env:WSL_UTF8 = '1'
    Invoke-WslRaw 'c1-list-utf8' '-l -v' | Out-Null
    Invoke-WslRaw 'c1-status-utf8' '--status' | Out-Null
} finally {
    if ($null -eq $oldUtf8) { Remove-Item Env:WSL_UTF8 -ErrorAction SilentlyContinue }
    else { $env:WSL_UTF8 = $oldUtf8 }
}
Read-Observation 'C1' 'Record encoding/BOM, columns, default marker, localized headers, WSL-absent text, and whether a WSL1 distro is present. If a WSL1 distro can be created, rerun the four captures and label copies c1-list-default-wsl1.bin etc.'

# C2: this export contains user paths and distribution GUIDs. Review and redact before copying it into the repo.
$registry = Join-Path $OutputDirectory 'lxss-dump.reg'
$reg = Start-Process -FilePath (Join-Path $env:SystemRoot 'System32/reg.exe') -ArgumentList @('export', 'HKCU\Software\Microsoft\Windows\CurrentVersion\Lxss', $registry, '/y') -Wait -PassThru -NoNewWindow
Add-Note "- **C2 registry export:** exit code $($reg.ExitCode); raw ``lxss-dump.reg``. Review user paths and GUIDs, redact before commit, and record redaction here."
Read-Observation 'C2' 'Record value names and Version, State, DefaultDistribution, BasePath, DefaultUid; state what was redacted.'

Invoke-WslRaw 'wsl-version' '--version' | Out-Null
Invoke-WslRaw 'wsl-status' '--status' | Out-Null

if ([string]::IsNullOrWhiteSpace($Distro)) {
    $Distro = Read-Host 'Enter the Ubuntu distro name shown by wsl -l -q'
}
if ([string]::IsNullOrWhiteSpace($Distro)) {
    throw 'A distro name is required for C3-C11 captures.'
}

# C3-C4 need a visible ConPTY and human input; preserve the observations alongside raw command output.
Add-Note '- **C3 terminal:** launched interactively below; stdout is intentionally not redirected so WSL receives the Windows Terminal ConPTY.'
Invoke-WslInteractive @('-d', $Distro, '--cd', '/tmp', '-e', 'sh', '-lc', 'printf "pty: "; stty size; printf "cwd: "; pwd; exec sh')
Read-Observation 'C3' 'In the live shell, resize the Windows Terminal and verify stty size/SIGWINCH; run a foreground sleep with a single INT trap, press Ctrl+C once, and verify one SIGINT and that wsl.exe survives. Record --cd/-e/-u outcomes.'
Read-Observation 'C4' 'Try vim and, if installed, claude and codex TUIs. Record rendering and input results for each.'

# C5 captures kernel, Landlock probe, user namespace/bwrap and AppArmor facts without assuming availability.
Invoke-WslRaw 'c5-kernel' "-d `"$Distro`" -e uname -r" | Out-Null
Invoke-WslRaw 'c5-landlock' "-d `"$Distro`" -e sh -lc 'thegn sandbox probe --json 2>/dev/null || echo thegn-probe-unavailable'" | Out-Null
Invoke-WslRaw 'c5-userns-bwrap' "-d `"$Distro`" -e sh -lc 'printf "userns="; unshare -Ur true >/dev/null 2>&1 && echo yes || echo no; printf "bwrap="; bwrap --unshare-user true >/dev/null 2>&1 && echo yes || echo no'" | Out-Null
Invoke-WslRaw 'c5-apparmor' "-d `"$Distro`" -e sh -lc 'test -d /sys/module/apparmor && echo module-present || echo module-absent; command -v aa-status >/dev/null && aa-status || echo aa-status-unavailable'" | Out-Null
Read-Observation 'C5' 'Record Landlock ABI, user namespace and bwrap results, and AppArmor presence.'

# C6 is a live state observation; the process is stopped in finally even on interruption.
$hold = Start-Process -FilePath $wsl.Source -ArgumentList @('-d', $Distro, '-e', '/bin/sleep', 'infinity') -PassThru -NoNewWindow
try {
    Read-Observation 'C6' 'With the sleep held, poll wsl -l -v past instanceIdleTimeout (at least 30 seconds) and record Running state. Then stop this hold and record how long the control distro takes to stop.'
} finally {
    if (-not $hold.HasExited) { Stop-Process -Id $hold.Id -Force }
}

# C7 requires a native Windows parent that explicitly creates an inheritable handle; it is recorded manually.
Read-Observation 'C7' 'Use a Windows parent process to pass inheritable fd/handle 3 to wsl.exe, then inspect /proc/self/fd in-distro. Record whether it survives.'

# C8 changes /etc/wsl.conf and terminates the distro, so the operator must back up and perform it deliberately.
Read-Observation 'C8' 'Back up /etc/wsl.conf, set [interop] enabled=false and appendWindowsPath=false, terminate the distro, then test an allowlisted variable with WSLENV=NAME and printenv. Restore the config and record whether the value arrives without appearing in argv.'

# C9 is optional and only meaningful on a policy-managed Windows device.
Invoke-RawRedirect 'c9-wsl-policy' "`"$($env:SystemRoot)\System32\reg.exe`" query HKLM\SOFTWARE\Policies\WSL /s"
Read-Observation 'C9' 'If this is policy-managed, compare policy values with wsl --status. Otherwise enter: deferred to device check W11; owner: Windows device owner.'

# C10 must use a disposable distro with no credentials. Avoid provisioning any user distro by accident.
Read-Observation 'C10' 'On a disposable credential-free distro only, export to stdout/file, import stdin as a temporary version-2 distro, compare hashes, sizes and elapsed time, then remove the temporary distro. Record exact commands and result.'

# C11 is bounded and must not expose arbitrary input values; use generated repeated characters only.
Read-Observation 'C11' 'Try generated 4, 8, 16 and 32 KiB arguments (up to 32,766 UTF-16 units) through wsl.exe -e; record the largest accepted length and failure mode.'

Add-Note ''
Add-Note '> Review this directory before sharing it. The registry export and command output may contain personal paths or distro names.'
Set-Content -LiteralPath $notesPath -Value $script:notes -Encoding utf8
Write-Host "Capture artifacts written to $OutputDirectory"
Write-Host 'Review/redact lxss-dump.reg and captured output before committing any fixture.'
