[CmdletBinding()]
param(
    [string]$OutputDirectory = (Join-Path $env:TEMP ('thegn-wsl-capture-' + [guid]::NewGuid().ToString('N'))),
    [ValidateSet('baseline', 'wsl1-present', 'localized', 'wsl-absent')]
    [string]$Scenario = 'baseline',
    [string]$Distro,
    [string]$DisposableDistro,
    [switch]$C1Only,
    [switch]$RunC8,
    [switch]$RunC10,
    [int]$IdleTimeoutSeconds = 30
)

$ErrorActionPreference = 'Stop'
$OutputDirectory = [System.IO.Path]::GetFullPath($OutputDirectory)
$runDirectory = Join-Path $OutputDirectory ((Get-Date -Format 'yyyyMMdd-HHmmss') + '-' + [guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $runDirectory -Force
$notesPath = Join-Path $runDirectory 'capture-notes.md'
$script:notes = [System.Collections.Generic.List[string]]::new()
$wslCommand = Get-Command wsl.exe -ErrorAction SilentlyContinue
$regExe = Join-Path $env:SystemRoot 'System32/reg.exe'

function Add-Note([string]$Text) {
    $script:notes.Add($Text)
}

function Save-Notes {
    Set-Content -LiteralPath $notesPath -Value $script:notes -Encoding utf8
}

function ConvertTo-WindowsArgument([string]$Value) {
    if ($Value.Length -gt 0 -and $Value -notmatch '[\s"]') { return $Value }
    $builder = [System.Text.StringBuilder]::new()
    [void]$builder.Append('"')
    $slashes = 0
    foreach ($character in $Value.ToCharArray()) {
        if ($character -eq '\') {
            $slashes++
        } elseif ($character -eq '"') {
            [void]$builder.Append(('\' * (2 * $slashes + 1)))
            [void]$builder.Append('"')
            $slashes = 0
        } else {
            if ($slashes -gt 0) { [void]$builder.Append(('\' * $slashes)) }
            [void]$builder.Append($character)
            $slashes = 0
        }
    }
    if ($slashes -gt 0) { [void]$builder.Append(('\' * (2 * $slashes))) }
    [void]$builder.Append('"')
    return $builder.ToString()
}

function Invoke-Capture([string]$Label, [string]$Executable, [string[]]$Arguments, [string]$InputFile) {
    $stdout = Join-Path $runDirectory "$Label.bin"
    $stderr = Join-Path $runDirectory "$Label.stderr.bin"
    $argumentLine = (($Arguments | ForEach-Object { ConvertTo-WindowsArgument $_ }) -join ' ')
    $start = @{
        FilePath               = $Executable
        ArgumentList           = $argumentLine
        RedirectStandardOutput = $stdout
        RedirectStandardError  = $stderr
        Wait                   = $true
        PassThru               = $true
        NoNewWindow            = $true
    }
    if ($InputFile) { $start.RedirectStandardInput = $InputFile }
    try {
        $process = Start-Process @start
        Add-Note "- ``$Label``: exit code $($process.ExitCode); raw stdout ``$Label.bin``; stderr ``$Label.stderr.bin``."
        return $process.ExitCode
    } catch {
        Add-Note "- ``$Label``: could not start: $($_.Exception.Message)"
        return 127
    }
}

function Read-CaptureText([string]$Label) {
    $path = Join-Path $runDirectory "$Label.bin"
    if (-not (Test-Path -LiteralPath $path)) { return '' }
    $bytes = [System.IO.File]::ReadAllBytes($path)
    if ($bytes.Length -ge 2 -and $bytes[0] -eq 0xFF -and $bytes[1] -eq 0xFE) {
        return [System.Text.Encoding]::Unicode.GetString($bytes, 2, $bytes.Length - 2)
    }
    if ($bytes.Length -ge 2 -and $bytes[1] -eq 0) { return [System.Text.Encoding]::Unicode.GetString($bytes) }
    return [System.Text.Encoding]::UTF8.GetString($bytes)
}

function Invoke-Wsl([string]$Label, [string[]]$Arguments) {
    if (-not $wslCommand) {
        Add-Note "- ``$Label``: blocked; ``wsl.exe`` is absent."
        return 127
    }
    return Invoke-Capture $Label $wslCommand.Source $Arguments $null
}

function Invoke-WslInteractive([string[]]$Arguments) {
    & $wslCommand.Source @Arguments
}

function Get-DistroState {
    $null = Invoke-Wsl 'c6-state-poll' @('--list', '--verbose')
    $listing = Read-CaptureText 'c6-state-poll'
    $line = $listing -split "`r?`n" | Where-Object { $_ -match [regex]::Escape($Distro) } | Select-Object -First 1
    if ($line -match '\bRunning\b') { return 'Running' }
    if ($line -match '\bStopped\b') { return 'Stopped' }
    return 'unknown'
}

function Poll-Distro([string]$Label, [int]$Seconds) {
    $samples = [System.Collections.Generic.List[string]]::new()
    for ($elapsed = 0; $elapsed -le $Seconds; $elapsed += 5) {
        $samples.Add("t=${elapsed}s $(Get-DistroState)")
        if ($elapsed -lt $Seconds) { Start-Sleep -Seconds ([Math]::Min(5, $Seconds - $elapsed)) }
    }
    Add-Note "- **${Label}:** $($samples -join '; ')."
}

function Read-Observation([string]$Check, [string]$Prompt) {
    $answer = Read-Host "$Check $Prompt (enter an observation or 'blocked: reason; owner')"
    Add-Note "- **$Check observation:** $answer"
}

try {
    if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
        throw 'Run this capture on Windows 11.'
    }
    $os = Get-CimInstance Win32_OperatingSystem
    $ubr = (Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion').UBR
    Add-Note '# WSL device capture'
    Add-Note "- **Scenario:** $Scenario."
    Add-Note "- **Windows:** $($os.Caption), build $($os.BuildNumber), UBR $ubr."
    Add-Note "- **Captured at:** $([DateTimeOffset]::Now.ToString('yyyy-MM-dd HH:mm:ss zzz'))."
    Add-Note "- **PowerShell:** $($PSVersionTable.PSVersion)."
    Add-Note "- **Windows Terminal:** $(if ($env:WT_SESSION) { 'WT_SESSION present' } else { 'not detected' })."
    Add-Note "- **Raw output directory:** ``$runDirectory``."

    if (-not $wslCommand) {
        Add-Note '- **WSL absent:** ``wsl.exe`` was not found; C1 absence scenario recorded.'
        Add-Note '- **C1:** not-installed text unavailable because the WSL executable is absent.'
        Save-Notes
        return
    }

    if ($Scenario -eq 'wsl-absent') {
        Add-Note '- **C1:** this host has ``wsl.exe``; a WSL-absent machine state cannot be simulated safely by this script.'
        $null = Invoke-Wsl 'c1-absent-list' @('--list', '--verbose')
        $null = Invoke-Wsl 'c1-absent-status' @('--status')
        Save-Notes
        return
    }

    $oldUtf8 = $env:WSL_UTF8
    try {
        Remove-Item Env:WSL_UTF8 -ErrorAction SilentlyContinue
        $null = Invoke-Wsl 'c1-list-default' @('--list', '--verbose')
        $null = Invoke-Wsl 'c1-status-default' @('--status')
        $env:WSL_UTF8 = '1'
        $null = Invoke-Wsl 'c1-list-utf8' @('--list', '--verbose')
        $null = Invoke-Wsl 'c1-status-utf8' @('--status')
    } finally {
        if ($null -eq $oldUtf8) { Remove-Item Env:WSL_UTF8 -ErrorAction SilentlyContinue }
        else { $env:WSL_UTF8 = $oldUtf8 }
    }
    Add-Note '- **C1:** outputs are raw byte captures. Record encoding/BOM, columns, default marker, localization and whether the requested WSL1 scenario was actually available.'
    if ($Scenario -eq 'localized') { Add-Note '- **C1 localized:** run this invocation under the selected Windows display language and record the language here.' }
    if ($Scenario -eq 'wsl1-present') { Add-Note '- **C1 WSL1:** confirm a WSL1 distro appears in the captured list; otherwise mark this scenario blocked.' }
    if ($C1Only) {
        Add-Note '- **C1-only:** stopped after list and status byte captures.'
        Save-Notes
        Write-Host "C1 capture artifacts written to $runDirectory"
        return
    }

    $registry = Join-Path $runDirectory 'lxss-dump.reg'
    $regRc = Invoke-Capture 'c2-registry-export' $regExe @('export', 'HKCU\Software\Microsoft\Windows\CurrentVersion\Lxss', $registry, '/y') $null
    if ($regRc -ne 0 -or -not (Test-Path -LiteralPath $registry)) {
        Add-Note "- **C2:** registry export failed explicitly (exit $regRc); no prior/stale export is present in this fresh run directory."
    } else {
        Add-Note '- **C2:** raw registry export is sensitive. Review and redact paths/GUIDs before publishing a copy.'
    }

    $null = Invoke-Wsl 'wsl-version' @('--version')
    $null = Invoke-Wsl 'wsl-status' @('--status')
    if ([string]::IsNullOrWhiteSpace($Distro)) { $Distro = Read-Host 'Enter the distro name shown by wsl --list --quiet' }
    if ([string]::IsNullOrWhiteSpace($Distro)) {
        Add-Note '- **C3-C11:** blocked; no distro was selected. C1/C2 notes and raw captures are saved.'
        Save-Notes
        Write-Host "Capture artifacts written to $runDirectory"
        return
    }

    if (-not $env:WT_SESSION) {
        Add-Note '- **C3/C4:** blocked; start this script from Windows Terminal to provide a real ConPTY.'
    } else {
        $null = Invoke-Wsl 'c3-kernel' @('-d', $Distro, '-e', 'uname', '-r')
        $kernel = Read-CaptureText 'c3-kernel'
        if ($kernel -notmatch 'microsoft-standard-WSL2') {
            Add-Note "- **C3:** blocked; selected distro did not identify itself as WSL2 (kernel: $($kernel.Trim()))."
        } else {
            $null = Invoke-Wsl 'c3-identity-size-cwd' @('-d', $Distro, '-u', 'root', '--cd', '/tmp', '-e', 'sh', '-lc', 'printf "identity="; id; printf "cwd="; pwd; printf "size="; stty size')
            Add-Note '- **C3:** shell launched with explicit ``-u root``; record identity, cwd and initial terminal size. Resize and Ctrl+C instructions were given before launch.'
            Write-Host "C3: In the shell, resize the terminal and check stty size/SIGWINCH; run trap 'echo INT' INT; sleep 120, press Ctrl+C once, and verify one SIGINT plus wsl.exe survival. C4: try vim, claude and codex if installed."
            Write-Host 'Exit the shell when those observations are complete.'
            Invoke-WslInteractive @('-d', $Distro, '-u', 'root', '--cd', '/tmp', '-e', 'sh', '-lc', 'printf "identity="; id; printf "cwd="; pwd; printf "size="; stty size; exec sh')
        }
        Read-Observation 'C3' 'Record identity, /tmp cwd, initial size, resize/SIGWINCH, and Ctrl+C results.'
        Read-Observation 'C4' 'Record vim, claude and codex rendering/input results, noting which are installed.'
    }

    $null = Invoke-Wsl 'c5-kernel' @('-d', $Distro, '-e', 'uname', '-r')
    $landlockCode = 'import ctypes, os; libc=ctypes.CDLL(None,use_errno=True); f=getattr(libc,"landlock_create_ruleset",None); r=f(None,0,1) if f else -1; print("abi="+str(r) if r>=0 else "error="+str(ctypes.get_errno())+" "+os.strerror(ctypes.get_errno()) if f else "error=landlock_create_ruleset symbol unavailable")'
    $null = Invoke-Wsl 'c5-landlock-abi' @('-d', $Distro, '-e', 'python3', '-c', $landlockCode)
    $null = Invoke-Wsl 'c5-userns' @('-d', $Distro, '-e', 'sh', '-lc', 'unshare -Ur true; rc=$?; printf "unshare_rc=%s\n" "$rc"; exit 0')
    $null = Invoke-Wsl 'c5-bwrap' @('-d', $Distro, '-e', 'sh', '-lc', 'bwrap --unshare-user true; rc=$?; printf "bwrap_rc=%s\n" "$rc"; exit 0')
    $null = Invoke-Wsl 'c5-apparmor' @('-d', $Distro, '-e', 'sh', '-lc', 'test -d /sys/module/apparmor; printf "apparmor_module_rc=%s\n" "$?"; if command -v aa-status >/dev/null; then aa-status; else echo aa-status-unavailable; fi')
    Read-Observation 'C5' 'Record Landlock ABI or exact error, separate userns and bwrap results, and AppArmor.'

    $null = Invoke-Wsl 'c6-timeout-control' @('--version')
    $hold = Start-Process -FilePath $wslCommand.Source -ArgumentList ((@('-d', $Distro, '-e', '/bin/sleep', 'infinity') | ForEach-Object { ConvertTo-WindowsArgument $_ }) -join ' ') -PassThru -NoNewWindow
    try {
        Start-Sleep -Seconds 2
        if ($hold.HasExited) { Add-Note '- **C6 held:** failed; the WSL sleep process exited before polling.' }
        else {
            Poll-Distro 'C6 held-state' ($IdleTimeoutSeconds + 5)
            Read-Observation 'C6' "Record WS09-P0-03 state transitions while held past $IdleTimeoutSeconds seconds. The script will stop the Windows hold process next."
        }
    } finally {
        if (-not $hold.HasExited) { Stop-Process -Id $hold.Id -Force }
    }
    Start-Sleep -Seconds 2
    $sleepCheckRc = Invoke-Wsl 'c6-control-sleep-check' @('-d', $Distro, '-e', 'sh', '-lc', 'if pgrep -x sleep >/dev/null; then echo stale-sleep-present; exit 1; else echo no-in-distro-sleep; fi')
    if ($sleepCheckRc -eq 0) { Add-Note '- **C6 control:** verified the in-distro sleep is gone before the no-hold run.' }
    else { Add-Note "- **C6 control:** could not verify sleep cleanup (exit $sleepCheckRc); no-hold comparison is inconclusive." }
    Poll-Distro 'C6 no-hold-control' ($IdleTimeoutSeconds + 5)

    Read-Observation 'C7' 'Record whether an inheritable Windows handle 3 survives and inspect /proc/self/fd.'

    if ($RunC8) {
        $c8BackupPath = '/tmp/thegn-wsl-capture-' + [guid]::NewGuid().ToString('N') + '.conf'
        $backupScript = "if [ -e /etc/wsl.conf ]; then cp -p /etc/wsl.conf '$c8BackupPath' || exit; echo present; else rm -f '$c8BackupPath'; echo absent; fi"
        $backupRc = Invoke-Wsl 'c8-backup-config' @('-d', $Distro, '-u', 'root', '-e', 'sh', '-lc', $backupScript)
        if ($backupRc -ne 0) {
            Add-Note "- **C8:** skipped because /etc/wsl.conf backup failed (exit $backupRc)."
        } else {
            $changeScript = 'printf "[interop]\nenabled=false\nappendWindowsPath=false\n" > /etc/wsl.conf'
            try {
                $null = Invoke-Wsl 'c8-write-config' @('-d', $Distro, '-u', 'root', '-e', 'sh', '-lc', $changeScript)
                $null = Invoke-Wsl 'c8-terminate-before-test' @('--terminate', $Distro)
                $env:THEGN_WSL_CAPTURE_NONSECRET = 'capture-only-value'
                $env:WSLENV = 'THEGN_WSL_CAPTURE_NONSECRET'
                $null = Invoke-Wsl 'c8-wslenv-test' @('-d', $Distro, '-e', 'printenv', 'THEGN_WSL_CAPTURE_NONSECRET')
                Add-Note "- **C8 value arrived:** $((Read-CaptureText 'c8-wslenv-test').Trim() -eq 'capture-only-value')."
            } finally {
                Remove-Item Env:THEGN_WSL_CAPTURE_NONSECRET, Env:WSLENV -ErrorAction SilentlyContinue
                $restoreScript = "if [ -e '$c8BackupPath' ]; then cp -p '$c8BackupPath' /etc/wsl.conf || exit; else rm -f /etc/wsl.conf; fi; rm -f '$c8BackupPath'"
                $null = Invoke-Wsl 'c8-restore-config' @('-d', $Distro, '-u', 'root', '-e', 'sh', '-lc', $restoreScript)
                $null = Invoke-Wsl 'c8-terminate-after-restore' @('--terminate', $Distro)
            }
        }
    } else { Add-Note '- **C8:** not run; opt in with ``-RunC8``. The generated value is non-secret and config restoration is automatic.' }

    $policyRc = Invoke-Capture 'c9-wsl-policy' $regExe @('query', 'HKLM\SOFTWARE\Policies\WSL', '/s') $null
    if ($policyRc -eq 0) { Read-Observation 'C9' 'Compare the captured policy values with wsl --status.' }
    else { Add-Note '- **C9:** deferred to device check W11; no accessible policy key was found.' }

    if ($RunC10) {
        if ([string]::IsNullOrWhiteSpace($DisposableDistro)) {
            Add-Note '- **C10:** blocked; ``-RunC10`` requires ``-DisposableDistro`` for a credential-free source distro.'
        } elseif ((Read-Host "Confirm '$DisposableDistro' is disposable and contains no credentials; type EXPORT to continue") -cne 'EXPORT') {
            Add-Note '- **C10:** skipped; credential-free disposable distro confirmation was not given.'
        } else {
            $tag = [guid]::NewGuid().ToString('N').Substring(0, 10)
            $importName = "thegncapture$tag"
            $importDirectory = Join-Path $runDirectory "import-$tag"
            $tarPath = Join-Path $runDirectory "export-$tag.tar"
            $null = New-Item -ItemType Directory -Path $importDirectory
            $timer = [System.Diagnostics.Stopwatch]::StartNew()
            $exportRc = Invoke-Capture 'c10-export' $wslCommand.Source @('--export', $DisposableDistro, '-') $null
            $timer.Stop()
            $exportSeconds = $timer.Elapsed.TotalSeconds
            $exportPath = Join-Path $runDirectory 'c10-export.bin'
            if (Test-Path $exportPath) { Move-Item -LiteralPath $exportPath -Destination $tarPath }
            $exportBytes = if (Test-Path $tarPath) { (Get-Item $tarPath).Length } else { 0 }
            $exportHash = if (Test-Path $tarPath) { (Get-FileHash -LiteralPath $tarPath -Algorithm SHA256).Hash } else { 'missing' }
            $importRc = 127
            $importSeconds = 0
            $importedBytes = 0
            $importedHash = 'not-created'
            try {
                $timer.Restart()
                $importRc = Invoke-Capture 'c10-import' $wslCommand.Source @('--import', $importName, $importDirectory, '-', '--version', '2') $tarPath
                $timer.Stop()
                $importSeconds = $timer.Elapsed.TotalSeconds
                if ($importRc -eq 0) {
                    $null = Invoke-Wsl 'c10-imported-uname' @('-d', $importName, '-e', 'uname', '-r')
                    $reexportRc = Invoke-Capture 'c10-imported-export' $wslCommand.Source @('--export', $importName, '-') $null
                    $reexportPath = Join-Path $runDirectory 'c10-imported-export.bin'
                    if ($reexportRc -eq 0 -and (Test-Path $reexportPath)) {
                        $importedBytes = (Get-Item -LiteralPath $reexportPath).Length
                        $importedHash = (Get-FileHash -LiteralPath $reexportPath -Algorithm SHA256).Hash
                    }
                } else { $reexportRc = 127 }
            } finally {
                $null = Invoke-Wsl 'c10-remove-import' @('--unregister', $importName)
                Remove-Item -LiteralPath $importDirectory -Recurse -Force -ErrorAction SilentlyContinue
            }
            Add-Note "- **C10:** export_rc=$exportRc export_bytes=$exportBytes export_sha256=$exportHash export_seconds=$([Math]::Round($exportSeconds, 2)); import_rc=$importRc import_seconds=$([Math]::Round($importSeconds, 2)); reexport_rc=$reexportRc reexport_bytes=$importedBytes reexport_sha256=$importedHash; imported distro name=$importName."
        }
    } else { Add-Note '- **C10:** not run; opt in with ``-RunC10 -DisposableDistro <credential-free distro>``.' }

    $largest = 0
    foreach ($size in @(4096, 8192, 16384, 32768)) {
        $payload = 'A' * $size
        $linuxCheck = 'test "${#1}" -eq ' + $size + '; printf "linux_arg_length=%s\n" "${#1}"'
        $arguments = @('-d', $Distro, '-e', 'sh', '-c', $linuxCheck, '_', $payload)
        $argLine = (($arguments | ForEach-Object { ConvertTo-WindowsArgument $_ }) -join ' ')
        $fullCommandLine = '"' + $wslCommand.Source + '" ' + $argLine
        $commandLength = $fullCommandLine.Length
        $rc = Invoke-Wsl "c11-arg-$size" $arguments
        $reported = Read-CaptureText "c11-arg-$size"
        Add-Note "- **C11 $size-byte argument:** Windows command-line length $commandLength UTF-16 code units; wsl exit $rc; Linux reported ``$($reported.Trim())``."
        if ($rc -eq 0 -and $reported -match "linux_arg_length=$size") { $largest = $size }
    }
    Add-Note "- **C11 largest verified argument:** $largest bytes; capture records the generated command's full Windows command-line length and first failing size."

    Add-Note ''
    Add-Note '> Review all captures. Publish only reviewed copies; registry data and distro output may contain personal paths or identifiers.'
    Save-Notes
    Write-Host "Capture artifacts written to $runDirectory"
} finally {
    if ($null -ne $oldUtf8) { $env:WSL_UTF8 = $oldUtf8 }
    if ($script:notes.Count -gt 0) { Save-Notes }
}
