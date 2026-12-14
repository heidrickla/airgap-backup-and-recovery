# Synthetic cmdlets used by the native receiver test. No Hyper-V connection.
$script:source = [pscustomobject]@{
    Id = [Guid]'4dd40000-5b70-4cb4-affe-03e4a9bda3ce'; Name = 'Today'; State = 'Running'
    AutomaticStartAction = 'Start'; Path = $null; Adapters = @([pscustomobject]@{SwitchName = 'Production'})
    Disks = @(
        [pscustomobject]@{Path = 'OS.avhdx'; ControllerType = 'SCSI'; ControllerNumber = 0; ControllerLocation = 0},
        [pscustomobject]@{Path = 'Data.vhdx'; ControllerType = 'SCSI'; ControllerNumber = 0; ControllerLocation = 1}
    )
}
$script:copy = $null

function Record-Fixture([string] $Event) { [IO.File]::AppendAllText($env:HYPERV_FIXTURE_TRACE, $Event + "`n") }

function Get-CimInstance([string] $ClassName) {
    if ($ClassName -ne 'Win32_ComputerSystemProduct') { throw 'Unexpected host lookup' }
    [pscustomobject]@{UUID = '44f10000-e74b-4c68-95c8-8bc223a123c9'}
}

function Get-VM([Guid] $Id = [Guid]::Empty) {
    $all = @($script:source)
    if ($script:copy) { $all += $script:copy }
    if ($env:HYPERV_FIXTURE_MODE -eq 'collision') {
        $all += [pscustomobject]@{Id = [Guid]'2de40000-5b70-4cb4-affe-03e4a9bda3ce'; Name = 'RECOVERY'}
    }
    if ($Id -eq [Guid]::Empty) { $all } else { $all | Where-Object Id -eq $Id }
}

function Get-VMDvdDrive($VM) {}
function Get-VMHardDiskDrive($VM) { $VM.Disks }
function Get-VMNetworkAdapter($VM) { $VM.Adapters }

function Get-VHD([string] $Path) {
    if (![IO.File]::Exists($Path)) { throw 'Missing synthetic disk' }
    $parent = if ($Path.EndsWith('OS.avhdx')) { 'Base.vhdx' }
    if ($parent -and $env:HYPERV_FIXTURE_MODE -eq 'external-parent') { $parent = '../external.vhdx' }
    [pscustomobject]@{ParentPath = $parent}
}

function Export-VM($VM, [string] $Path, [string] $CaptureLiveState) {
    if ($VM.Id -ne $script:source.Id -or $CaptureLiveState -ne 'CaptureDataConsistentState') {
        throw 'Expected a data-consistent live export of the original VM'
    }
    Record-Fixture 'export:production-checkpoint'
    $root = Join-Path $Path $VM.Name
    foreach ($dir in @('Virtual Machines','Virtual Hard Disks','Snapshots')) {
        [void][IO.Directory]::CreateDirectory((Join-Path $root $dir))
    }
    [IO.File]::WriteAllText((Join-Path $root ('Virtual Machines/' + $VM.Id + '.vmcx')), 'Synthetic VM configuration')
    [IO.File]::WriteAllText((Join-Path $root 'Snapshots/point.vmcx'), 'Synthetic checkpoint configuration')
    foreach ($name in @('OS.avhdx','Base.vhdx','Data.vhdx')) {
        if ($env:HYPERV_FIXTURE_MODE -ne 'missing-disk' -or $name -ne 'Data.vhdx') {
            $file = Join-Path $root ('Virtual Hard Disks/' + $name)
            if ($name -eq 'Data.vhdx' -and $env:HYPERV_FIXTURE_MODE -eq 'large-disk') {
                # Cross pipe and copy buffer boundaries. Keep a non-aligned tail.
                $bytes = [byte[]]::new(3MB + 79)
                $bytes[0] = 255
                $bytes[1MB] = 26
                $bytes[-1] = 128
                [IO.File]::WriteAllBytes($file, $bytes)
            } else {
                [IO.File]::WriteAllText($file, $name + ': file content')
            }
        }
    }
}

function Compare-VM(
    [string] $Path, [switch] $Copy, [switch] $GenerateNewId, [string] $VirtualMachinePath,
    [string] $SnapshotFilePath, [string] $SmartPagingFilePath, [string] $VhdDestinationPath,
    [string] $VhdSourcePath, $CompatibilityReport
) {
    if ($CompatibilityReport) {
        if ($CompatibilityReport.VM.Adapters[0].SwitchName) { throw 'Import plan still has a production connection' }
        Record-Fixture 'compare:network-isolated'
        return $CompatibilityReport
    }
    if (!$Copy -or !$GenerateNewId -or ![IO.File]::Exists($Path) -or
        @($SnapshotFilePath,$SmartPagingFilePath,$VhdDestinationPath | Where-Object { $_ -ne $VirtualMachinePath }).Count) {
        throw 'Expected an exact copy plan with private destinations'
    }
    $planned = [pscustomobject]@{
        Id = [Guid]::NewGuid(); Name = 'Today'; State = 'Off'; AutomaticStartAction = 'Start'
        Adapters = @([pscustomobject]@{SwitchName = 'Production'}); Path = $VirtualMachinePath
        Disks = @($script:source.Disks | ForEach-Object {
            [pscustomobject]@{Path = (Join-Path $VhdDestinationPath $_.Path); ControllerType = $_.ControllerType
                ControllerNumber = $_.ControllerNumber; ControllerLocation = $_.ControllerLocation}
        })
    }
    Record-Fixture 'compare:copy-with-new-id'
    return [pscustomobject]@{VM = $planned; Incompatibilities = @(); VhdSourcePath = $VhdSourcePath}
}

function Disconnect-VMNetworkAdapter($VMNetworkAdapter) {
    foreach ($adapter in $VMNetworkAdapter) { $adapter.SwitchName = $null }
    Record-Fixture 'disconnect:planned-adapters'
}

function Import-VM($CompatibilityReport) {
    $script:copy = $CompatibilityReport.VM
    if ($script:copy.Adapters[0].SwitchName -or $script:copy.Id -eq $script:source.Id) { throw 'Unexpected import target' }
    Record-Fixture 'import:isolated-copy'
    foreach ($disk in $script:copy.Disks) {
        [IO.File]::Copy((Join-Path $CompatibilityReport.VhdSourcePath ([IO.Path]::GetFileName($disk.Path))), $disk.Path)
    }
    if ($env:HYPERV_FIXTURE_MODE -eq 'interrupt-import') { throw 'Simulated partial import after registration' }
    return $script:copy
}

function Set-VM($VM, [string] $AutomaticStartAction) {
    if ($VM.Id -ne $script:copy.Id -or $AutomaticStartAction -ne 'Nothing') { throw 'Unexpected automatic start policy' }
    $VM.AutomaticStartAction = $AutomaticStartAction
    Record-Fixture 'autostart:off'
}

function Rename-VM($VM, [string] $NewName) {
    if ($VM.Id -ne $script:copy.Id) { throw 'Unexpected VM rename' }
    $VM.Name = $NewName
    Record-Fixture 'name:copy'
    if ($env:HYPERV_FIXTURE_MODE -eq 'bad-readback') { $VM.Adapters[0].SwitchName = 'Production' }
}

function Remove-VM($VM, [switch] $Force) {
    if (!$Force -or $VM.Id -ne $script:copy.Id -or $VM.Id -eq $script:source.Id) { throw 'Unsafe cleanup target' }
    Record-Fixture 'remove:owned-copy'
    $script:copy = $null
}

function Stop-VM { throw 'The isolated test must never need to stop a VM' }
