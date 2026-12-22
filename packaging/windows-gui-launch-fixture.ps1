param(
    [Parameter(Mandatory = $true)]
    [string] $PackageDir,
    [int] $ObserveSeconds = 10,
    [switch] $FailureCase,
    [switch] $RegressionErrorThenGreeting,
    [switch] $RegressionProviderLossAfterError,
    [switch] $RegressionForceCleanupFailure
)

$ErrorActionPreference = 'Stop'
Import-Module (Join-Path $PSScriptRoot 'windows_gui_observation.psm1') -Force

# Resolve relative package paths in this PowerShell runspace before launching a
# child whose WorkingDirectory is the isolated fixture directory.
$guiCandidate = Join-Path $PackageDir 'bin\thegn-gui.exe'
$daemonCandidate = Join-Path $PackageDir 'bin\thegn.exe'
foreach ($path in @($guiCandidate, $daemonCandidate)) {
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
        throw "Missing staged executable: $path"
    }
}
$gui = (Resolve-Path -LiteralPath $guiCandidate).ProviderPath
$daemon = (Resolve-Path -LiteralPath $daemonCandidate).ProviderPath

# Every writable root and the endpoint are set on the fixture children only.
# The operator's PowerShell environment remains untouched, even after cleanup.
$fixtureRoot = Join-Path ([IO.Path]::GetTempPath()) ("thegn-gui-win-" + [guid]::NewGuid().ToString('N'))
$roots = @{
    THEGN_DIR = Join-Path $fixtureRoot 'app'
    THEGN_PROFILE = 'fixture'
    THEGN_LOG_DIR = Join-Path $fixtureRoot 'logs'
    HOME = Join-Path $fixtureRoot 'home'
    USERPROFILE = Join-Path $fixtureRoot 'profile'
    LOCALAPPDATA = Join-Path $fixtureRoot 'local'
    APPDATA = Join-Path $fixtureRoot 'roaming'
    XDG_CONFIG_HOME = Join-Path $fixtureRoot 'config'
    XDG_STATE_HOME = Join-Path $fixtureRoot 'state'
    XDG_DATA_HOME = Join-Path $fixtureRoot 'data'
    XDG_CACHE_HOME = Join-Path $fixtureRoot 'cache'
    XDG_RUNTIME_DIR = Join-Path $fixtureRoot 'runtime'
    TEMP = Join-Path $fixtureRoot 'temp'
    TMP = Join-Path $fixtureRoot 'temp'
}
$fixtureDirectories = @($fixtureRoot) + @($roots.Values | Where-Object { $_ -ne 'fixture' })
$pipePath = "\\.\pipe\thegn-gui-fixture-$([guid]::NewGuid().ToString('N'))"
$childEnvironment = @{} + $roots
$childEnvironment['THEGN_CONTROL_SOCKET'] = $pipePath
$workingDirectory = $fixtureRoot
$daemonProcess = $null
$guiProcess = $null
$script:fixtureWindowSeen = $false
$script:fixtureAccessibilitySeen = $false
$script:fixtureSelectedPipeFailureSeen = $false

function Start-FixtureProcess {
    param(
        [Parameter(Mandatory = $true)][string] $FilePath,
        [Parameter(Mandatory = $true)][string[]] $ArgumentList,
        [Parameter(Mandatory = $true)][hashtable] $Environment,
        [Parameter(Mandatory = $true)][string] $WorkingDirectory,
        [switch] $Hidden
    )

    $startInfo = [Diagnostics.ProcessStartInfo]::new()
    $startInfo.FileName = $FilePath
    # The fixture arguments are fixed words plus a generated pipe name, which
    # contains no whitespace or quoting characters.
    $startInfo.Arguments = $ArgumentList -join ' '
    $startInfo.WorkingDirectory = $WorkingDirectory
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = [bool]$Hidden
    if ($Hidden) { $startInfo.WindowStyle = [Diagnostics.ProcessWindowStyle]::Hidden }
    foreach ($name in $Environment.Keys) {
        $startInfo.EnvironmentVariables[$name] = [string]$Environment[$name]
    }
    return [Diagnostics.Process]::Start($startInfo)
}

function Get-GuiWindow {
    param([Parameter(Mandatory = $true)][int] $ProcessId)

    $processCondition = [System.Windows.Automation.PropertyCondition]::new(
        [System.Windows.Automation.AutomationElement]::ProcessIdProperty,
        $ProcessId
    )
    $windowCondition = [System.Windows.Automation.PropertyCondition]::new(
        [System.Windows.Automation.AutomationElement]::ControlTypeProperty,
        [System.Windows.Automation.ControlType]::Window
    )
    $condition = [System.Windows.Automation.AndCondition]::new(
        [System.Windows.Automation.Condition[]]@($processCondition, $windowCondition)
    )
    # Desktop Children limits discovery to top-level windows. All later
    # searches start at this launched process's window, never the full desktop.
    $windows = [System.Windows.Automation.AutomationElement]::RootElement.FindAll(
        [System.Windows.Automation.TreeScope]::Children,
        $condition
    )
    if ($windows.Count -gt 0) {
        $script:fixtureWindowSeen = $true
        return $windows[0]
    }
    if ($script:fixtureWindowSeen) {
        throw 'Windows UI Automation observation was lost: the launched GUI window disappeared'
    }
    return $null
}

function Get-GuiConnectionObservation {
    param([Parameter(Mandatory = $true)][int] $ProcessId)
    $window = Get-GuiWindow -ProcessId $ProcessId
    if ($null -eq $window) {
        return [pscustomobject]@{ Accessible = $false; Connected = $false; SelectedPipeFailure = $false }
    }
    # Query once per poll so accessibility state and toast names come from the
    # same provider snapshot. A previously working provider may not disappear
    # behind a still-live HWND without failing this fixture.
    $elements = $window.FindAll(
        [System.Windows.Automation.TreeScope]::Descendants,
        [System.Windows.Automation.Condition]::TrueCondition
    )
    if ($elements.Count -eq 0) {
        if ($script:fixtureAccessibilitySeen) {
            throw 'Windows UI Automation observation was lost: the launched GUI accessibility tree became empty'
        }
        return [pscustomobject]@{ Accessible = $false; Connected = $false; SelectedPipeFailure = $false }
    }
    $script:fixtureAccessibilitySeen = $true
    $names = [Collections.Generic.List[string]]::new()
    $appOwnedEvidence = $window.Current.HelpText -ceq 'thegn application'
    foreach ($element in $elements) {
        # A stale element means this poll did not provide complete evidence.
        # Let it fail the fixture instead of treating missing data as negative.
        $current = $element.Current
        $names.Add([string]$current.Name)
        if ($current.HelpText -ceq 'thegn application') {
            $appOwnedEvidence = $true
        }
    }
    $evidence = Get-WindowsGuiConnectionEvidence -Names $names.ToArray() -PipePath $pipePath `
        -AppOwnedEvidence $appOwnedEvidence `
        -FailureCase ([bool]$FailureCase) `
        -SelectedPipeFailurePreviouslyObserved $script:fixtureSelectedPipeFailureSeen
    return [pscustomobject]@{
        Accessible = $true
        Connected = $evidence.Connected
        SelectedPipeFailure = $evidence.SelectedPipeFailure
    }
}

function Wait-FixturePipe {
    param([Parameter(Mandatory = $true)][int] $TimeoutMilliseconds)

    if (-not ('ThegnFixture.NativePipe' -as [type])) {
        Add-Type -TypeDefinition @'
using System.Runtime.InteropServices;
namespace ThegnFixture {
    public static class NativePipe {
        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        public static extern bool WaitNamedPipe(string name, uint timeout);
    }
}
'@
    }
    return [ThegnFixture.NativePipe]::WaitNamedPipe($pipePath, [uint32]$TimeoutMilliseconds)
}

try {
    # Put setup inside try so even directory creation or startup failures reach
    # the same independently verified child and root cleanup.
    $null = New-Item -ItemType Directory -Force -Path $fixtureDirectories
    Add-Type -AssemblyName UIAutomationClient
    Add-Type -AssemblyName UIAutomationTypes

    if (-not $FailureCase) {
        $daemonProcess = Start-FixtureProcess -FilePath $daemon `
            -ArgumentList @('daemon', '--socket', $pipePath) `
            -Environment $childEnvironment -WorkingDirectory $workingDirectory -Hidden

        # WaitNamedPipe observes availability without opening a client instance,
        # leaving the listener available for the GUI's first connection.
        $ready = $false
        for ($attempt = 0; $attempt -lt 100; $attempt++) {
            if ($daemonProcess.HasExited) {
                throw "Isolated thegn daemon exited with code $($daemonProcess.ExitCode) before pipe readiness"
            }
            if (Wait-FixturePipe -TimeoutMilliseconds 100) {
                $ready = $true
                break
            }
            Start-Sleep -Milliseconds 100
        }
        if (-not $ready) {
            throw 'Timed out waiting for the isolated daemon named pipe to become available'
        }
    }

    $guiProcess = Start-FixtureProcess -FilePath $gui `
        -ArgumentList @('--socket', $pipePath) `
        -Environment $childEnvironment -WorkingDirectory $workingDirectory

    $deadline = [DateTime]::UtcNow.AddSeconds($ObserveSeconds)
    $accessible = $false
    $observed = $false
    $selectedPipeFailureObserved = $false
    $observationCount = 0
    while ($true) {
        if ($guiProcess.HasExited) {
            $null = Get-WindowsGuiConnectionEvidence -Names @() -PipePath $pipePath -ProcessAlive $false
        }
        if (-not $FailureCase -and $daemonProcess.HasExited) {
            throw "Isolated thegn daemon exited with code $($daemonProcess.ExitCode) before the GUI greeting"
        }
        try {
            $observation = Get-GuiConnectionObservation -ProcessId $guiProcess.Id
            if ($observation.Accessible) { $accessible = $true }
            $observationCount++
            if ($RegressionErrorThenGreeting) {
                # Deterministically exercise the forbidden error-then-greeting
                # transition without depending on notification timing.
                $observation = @{ Connected = ($observationCount -ge 2); SelectedPipeFailure = ($observationCount -ge 1) }
            }
            if ($FailureCase) {
                if ($observation.Connected) {
                    throw 'The launched GUI connected to a daemon during the failure case'
                }
                if ($observation.SelectedPipeFailure) {
                    $selectedPipeFailureObserved = $true
                    $script:fixtureSelectedPipeFailureSeen = $true
                }
                if ($RegressionProviderLossAfterError -and $selectedPipeFailureObserved) {
                    # Exercise the production observer with the native window
                    # chrome that remains when the app's provider disappears.
                    $null = Get-WindowsGuiConnectionEvidence -Names @('Minimize', 'Maximize', 'Close') `
                        -PipePath $pipePath -FailureCase $true `
                        -SelectedPipeFailurePreviouslyObserved $true
                }
            }
            elseif ($observation.Connected) {
                $observed = $true
                break
            }
        }
        catch [System.Windows.Automation.ElementNotAvailableException] {
            throw 'Windows UI Automation observation was lost: an element became unavailable'
        }
        catch [System.Runtime.InteropServices.COMException] {
            throw "Windows UI Automation observation was lost: $($_.Exception.Message)"
        }
        $remainingMilliseconds = [int][Math]::Ceiling(($deadline - [DateTime]::UtcNow).TotalMilliseconds)
        if ($remainingMilliseconds -le 0) { break }
        Start-Sleep -Milliseconds ([Math]::Min(200, $remainingMilliseconds))
    }

    if (-not $accessible) {
        throw 'The launched GUI did not expose its own window and accessibility tree'
    }
    if ($FailureCase -and -not $selectedPipeFailureObserved) {
        throw "The launched GUI exposed no connection-failure status containing its selected pipe ($pipePath) within $ObserveSeconds seconds"
    }
    if (-not $FailureCase -and -not $observed) {
        throw "The launched GUI exposed no daemon greeting for its selected pipe within $ObserveSeconds seconds"
    }
    if ($RegressionErrorThenGreeting -and -not $FailureCase) {
        throw '-RegressionErrorThenGreeting requires -FailureCase'
    }
    $successMessage = if ($FailureCase) {
        "PASS: launched GUI exposed selected-pipe failure evidence ($pipePath) for $ObserveSeconds seconds"
    }
    else {
        'PASS: launched GUI exposed its isolated daemon greeting over its selected named pipe'
    }
}
finally {
    $cleanupFailures = [Collections.Generic.List[string]]::new()
    foreach ($process in @($guiProcess, $daemonProcess)) {
        if ($null -ne $process) {
            try {
                if (-not $process.HasExited) {
                    try { $process.Kill() }
                    catch {
                        if (-not $process.HasExited) {
                            $cleanupFailures.Add("Process $($process.Id) could not be stopped: $($_.Exception.Message)")
                        }
                    }
                }
            }
            catch {
                $cleanupFailures.Add("Process $($process.Id) state check failed: $($_.Exception.Message)")
            }
            try {
                if (-not $process.WaitForExit(10000)) {
                    $cleanupFailures.Add("Process $($process.Id) did not exit within 10 seconds")
                }
                elseif (-not $process.HasExited) {
                    $cleanupFailures.Add("Process $($process.Id) still reports running after WaitForExit")
                }
            }
            catch {
                $cleanupFailures.Add("Process exit wait failed: $($_.Exception.Message)")
            }
            finally {
                try { $process.Dispose() }
                catch { $cleanupFailures.Add("Process handle disposal failed: $($_.Exception.Message)") }
            }
        }
    }
    try {
        if (Test-Path -LiteralPath $fixtureRoot) {
            Remove-Item -LiteralPath $fixtureRoot -Recurse -Force
        }
        if (Test-Path -LiteralPath $fixtureRoot) {
            $cleanupFailures.Add("Fixture root remains after cleanup: $fixtureRoot")
        }
    }
    catch {
        $cleanupFailures.Add("Fixture root cleanup failed: $($_.Exception.Message)")
    }
    if ($RegressionForceCleanupFailure) {
        $cleanupFailures.Add('Forced cleanup failure requested for regression coverage')
    }
    if ($cleanupFailures.Count -gt 0) {
        throw ($cleanupFailures -join '; ')
    }
}

# Reached only when the try body and every verified cleanup step succeeded.
Write-Output $successMessage
