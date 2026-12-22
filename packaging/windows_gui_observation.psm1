function Get-WindowsGuiConnectionEvidence {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)][AllowEmptyCollection()][AllowEmptyString()][string[]] $Names,
        [Parameter(Mandatory = $true)][string] $PipePath,
        [bool] $AppOwnedEvidence = $false,
        [bool] $ProviderAvailable = $true,
        [bool] $ProcessAlive = $true,
        [bool] $FailureCase = $false,
        [bool] $SelectedPipeFailurePreviouslyObserved = $false
    )

    if (-not $ProcessAlive) {
        throw 'The launched GUI process exited; connection observation was lost before evidence was complete'
    }
    if (-not $ProviderAvailable) {
        throw 'Windows UI Automation observation was lost before connection evidence was complete'
    }

    # The app places this marker in the HelpText of its AccessKit root node.
    # Descendants may still be supplied by Windows itself after the app's
    # provider disappears, so after the selected-pipe error every poll must
    # positively identify app-owned content.
    if ($FailureCase -and $SelectedPipeFailurePreviouslyObserved -and -not $AppOwnedEvidence) {
        throw 'Windows UI Automation observation was lost: app-owned accessibility evidence disappeared after selected-pipe failure evidence'
    }

    $connected = $false
    $selectedPipeFailure = $false
    foreach ($name in $Names) {
        # from_app.rs appends this exact suffix when identical toasts coalesce.
        if ($name -match '^Done notification: Connected to the daemon(?:, repeated [1-9][0-9]* times)?$') {
            $connected = $true
        }
        if ($name -match '^(Error|Warning|Info) notification: daemon:' -and
            $name.IndexOf($PipePath, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
            $selectedPipeFailure = $true
        }
    }
    return [pscustomobject]@{
        Connected = $connected
        SelectedPipeFailure = $selectedPipeFailure
    }
}

Export-ModuleMember -Function Get-WindowsGuiConnectionEvidence
