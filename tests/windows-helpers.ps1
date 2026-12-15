# Parse the same scripts that ship with the two recovery paths using the
# inbox Windows PowerShell parser. This does not run a recovery operation.
[CmdletBinding()]
param([string]$Root = (Split-Path -Parent $PSScriptRoot))

$ErrorActionPreference = 'Stop'
if ($PSVersionTable.PSVersion.Major -ne 5) { throw 'Use Windows PowerShell 5.1 for this test.' }
foreach ($file in @(
    'tools/airgap-directory/windows-recovery.ps1',
    'tools/airgap-forest-inventory.ps1',
    'tools/hyperv-native.ps1',
    'engine/src/win_driver_services.ps1'
)) {
    $path = (Resolve-Path -LiteralPath (Join-Path $Root $file)).ProviderPath
    $errors = $null
    [void][System.Management.Automation.Language.Parser]::ParseFile($path, [ref]$null, [ref]$errors)
    if ($errors.Count) {
        foreach ($issue in $errors) {
            Write-Output "$file line $($issue.Extent.StartLineNumber) $($issue.ErrorId)"
        }
        throw "Invalid Windows PowerShell in $file"
    }
    Write-Output "Parsed $file"
}
