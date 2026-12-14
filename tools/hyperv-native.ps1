# Run as the forced command of the dedicated Airgap Hyper-V SSH account.
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string] $Spool,
    [string] $RestoreRoot
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$WarningPreference = 'SilentlyContinue'
$InformationPreference = 'SilentlyContinue'
$utf8 = [Text.UTF8Encoding]::new($false, $true)
$separator = [IO.Path]::DirectorySeparatorChar
$comparison = [StringComparison]::OrdinalIgnoreCase

function Open-RequestStream {
    # Windows PowerShell can stall inside Console.OpenStandardInput on a long
    # OpenSSH pipe. Read the redirected handle as a file, without owning it.
    if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
        return [IO.BufferedStream]::new([Console]::OpenStandardInput())
    }
    if (-not [Console]::IsInputRedirected) { throw 'Expected redirected SSH input' }
    Add-Type -Namespace Airgap -Name Stdin -MemberDefinition @'
[System.Runtime.InteropServices.DllImport("kernel32.dll", SetLastError = true)]
public static extern System.IntPtr GetStdHandle(int nStdHandle);
'@
    $handle = [Microsoft.Win32.SafeHandles.SafeFileHandle]::new([Airgap.Stdin]::GetStdHandle(-10), $false)
    if ($handle.IsInvalid) { throw 'No SSH input handle' }
    return [IO.FileStream]::new($handle, [IO.FileAccess]::Read, 64KB, $false)
}

function Test-Id([string] $Id) {
    return $Id -cmatch '\A[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\z' -and
        $Id -cne '00000000-0000-0000-0000-000000000000' -and $Id -cne 'ffffffff-ffff-ffff-ffff-ffffffffffff'
}

function Get-HostIdentity {
    $value = ([string](Get-CimInstance -ClassName Win32_ComputerSystemProduct).UUID).ToLowerInvariant()
    if (!(Test-Id $value)) { throw 'Invalid Hyper-V host identity' }
    return $value
}

function Assert-Fields($Record, [string[]] $Fields) {
    if ($null -eq $Record -or $Record -isnot [pscustomobject]) { throw 'Invalid Hyper-V message' }
    $actual = @($Record.PSObject.Properties.Name)
    if ($actual.Count -ne $Fields.Count -or @($Fields | Where-Object { $actual -cnotcontains $_ }).Count) {
        throw 'Unexpected Hyper-V message fields'
    }
}

function Read-Record([IO.Stream] $InputStream, [int] $Limit, [ref] $ByteCount) {
    $record = [IO.MemoryStream]::new()
    try {
        while ($record.Length -lt $Limit - 1) {
            $octet = $InputStream.ReadByte()
            if ($octet -lt 0) { break }
            if ($octet -eq 10) {
                if ($null -ne $ByteCount) { $ByteCount.Value = $record.Length + 1 }
                return ($utf8.GetString($record.ToArray()) | ConvertFrom-Json)
            }
            $record.WriteByte([byte]$octet)
        }
        throw 'Incomplete or oversized Hyper-V message'
    } finally { $record.Dispose() }
}

function Write-Record([IO.Stream] $OutputStream, $Record, [int] $Limit) {
    $data = $utf8.GetBytes((ConvertTo-Json -InputObject $Record -Depth 8 -Compress) + "`n")
    if ($data.Length -gt $Limit) { throw 'Oversized Hyper-V message' }
    $OutputStream.Write($data, 0, $data.Length)
}

function Get-PrivateRoot([string] $Path) {
    if (![IO.Path]::IsPathRooted($Path) -or $Path.StartsWith('\\') -or
        ($separator -eq '\' -and $Path -cnotmatch '\A[A-Za-z]:[\\/]')) {
        throw 'Hyper-V storage requires an absolute path on a local drive'
    }
    $directory = [IO.DirectoryInfo]::new($Path)
    if ($null -eq $directory.Parent) { throw 'Choose a dedicated Hyper-V directory' }
    for ($current = $directory; $null -ne $current; $current = $current.Parent) {
        if (!$current.Exists -or ($current.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw 'The Hyper-V directory is unavailable or crosses a reparse point'
        }
    }
    return $directory.FullName.TrimEnd($separator)
}

function Test-Under([string] $Path, [string] $Root) {
    return [IO.Path]::GetFullPath($Path).StartsWith($Root + $separator, $comparison)
}

function Assert-Reserve([string] $Path, [decimal] $Bytes) {
    $volume = [IO.DriveInfo]::new([IO.Path]::GetPathRoot($Path))
    if ($volume.AvailableFreeSpace -lt ($Bytes + 1GB)) { throw 'Hyper-V storage has reached its reserve' }
}

function New-PrivateDirectory([string] $Root) {
    $path = Join-Path $Root ('airgap-' + [Guid]::NewGuid().ToString('N'))
    if ([IO.Directory]::Exists($path) -or [IO.File]::Exists($path)) { throw 'Hyper-V staging conflict' }
    [void][IO.Directory]::CreateDirectory($path)
    return $path
}

function Get-ExportPath([string] $Root, [string] $Relative) {
    if ($utf8.GetByteCount($Relative) -gt 1024 -or
        $Relative -cnotmatch '\A(Virtual Machines|Virtual Hard Disks|Snapshots)/[^/]+(?:/[^/]+)*\z') {
        throw 'Invalid Hyper-V export path'
    }
    foreach ($part in $Relative.Split('/')) {
        if ($part -match '[\x00-\x1f\x7f<>:"\\|?*]|^ |[. ]$' -or
            $part -match '\A(?:CON|PRN|AUX|NUL|CONIN\$|CONOUT\$|COM[1-9\u00B9\u00B2\u00B3]|LPT[1-9\u00B9\u00B2\u00B3])(?:\.|\z)') {
            throw 'Invalid Hyper-V export file name'
        }
    }
    $full = Join-Path $Root ($Relative.Replace([char]'/', $separator))
    if (!(Test-Under $full $Root)) { throw 'Hyper-V export path escapes its staging directory' }
    return $full
}

function Get-ExportFiles([string] $Root, [string] $Directory) {
    foreach ($entry in [IO.DirectoryInfo]::new($Directory).EnumerateFileSystemInfos()) {
        if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Hyper-V export contains a reparse point' }
        if ($entry.Attributes -band [IO.FileAttributes]::Directory) {
            Get-ExportFiles $Root $entry.FullName
        } else {
            $relative = $entry.FullName.Substring($Root.Length + 1).Replace($separator, [char]'/')
            [void](Get-ExportPath $Root $relative)
            [ordered]@{path = $relative; bytes = [long]$entry.Length}
        }
    }
}

function Test-VhdPath([string] $Path) { return $Path -match '\.(?:avhdx?|vhdx?)\z' }

function Get-VirtualDisks($Machine) {
    $slots = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    foreach ($drive in @(Get-VMHardDiskDrive -VM $Machine)) {
        $slot = '{0}:{1}:{2}' -f $drive.ControllerType, $drive.ControllerNumber, $drive.ControllerLocation
        if (!$drive.Path -or !(Test-VhdPath $drive.Path) -or !$slots.Add($slot) -or
            ($drive.PSObject.Properties['SupportPersistentReservations'] -and $drive.SupportPersistentReservations)) {
            throw 'Hyper-V found a passthrough, shared or unsupported virtual disk'
        }
        [pscustomobject]@{slot = $slot; path = [string]$drive.Path}
    }
}

function Assert-SourceState($Vm) {
    if ([string]$Vm.State -cnotin @('Off','Running')) { throw 'Hyper-V VM must be running or off' }
    if (@(Get-VMDvdDrive -VM $Vm | Where-Object Path).Count) { throw 'Detach external virtual DVD media before backup' }
    foreach ($cmd in @('Get-VMAssignableDevice','Get-VMGpuPartitionAdapter','Get-VMFloppyDiskDrive')) {
        if (Get-Command $cmd -ErrorAction SilentlyContinue) {
            $devices = @(& $cmd -VM $Vm)
            if ($cmd -eq 'Get-VMFloppyDiskDrive') { $devices = @($devices | Where-Object Path) }
            if ($devices.Count) { throw 'Remove external device assignments before Hyper-V backup' }
        }
    }
}

function Get-ExactVm([string] $Id) {
    $items = @(Get-VM -Id ([Guid]$Id))
    if ($items.Count -ne 1 -or $items[0].Id.ToString() -cne $Id) { throw 'Hyper-V VM identity changed' }
    return $items[0]
}

function Copy-Verified([IO.Stream] $Source, [IO.Stream] $Target, [long] $Bytes) {
    $hash = [Security.Cryptography.SHA256]::Create()
    $buffer = [byte[]]::new(1MB)
    try {
        while ($Bytes -gt 0) {
            $count = $Source.Read($buffer, 0, [int][Math]::Min($buffer.Length, $Bytes))
            if (!$count) { throw 'Hyper-V export file ended early' }
            $Target.Write($buffer, 0, $count)
            [void]$hash.TransformBlock($buffer, 0, $count, $null, 0)
            $Bytes -= $count
        }
        [void]$hash.TransformFinalBlock([byte[]]::new(0), 0, 0)
        return ,$hash.Hash
    } finally { $hash.Dispose() }
}

function Read-Exact([IO.Stream] $InputStream, [int] $Length) {
    $bytes = [byte[]]::new($Length)
    $offset = 0
    while ($offset -lt $Length) {
        $n = $InputStream.Read($bytes, $offset, $Length - $offset)
        if (!$n) { throw 'Hyper-V export digest ended early' }
        $offset += $n
    }
    return ,$bytes
}

function Assert-End([IO.Stream] $InputStream) {
    if ($InputStream.ReadByte() -ne -1) { throw 'Hyper-V request contained extraneous data' }
}

function Assert-Manifest($Manifest, $Subject, [string] $Root) {
    Assert-Fields $Manifest @('version','host','vm','configuration','disks','files')
    if ($Manifest.version -ne 1 -or $Manifest.host -cne $Subject.instance -or $Manifest.vm -cne $Subject.identity -or
        $Manifest.configuration -ine ('Virtual Machines/' + $Subject.identity + '.vmcx') -or
        $Manifest.files -isnot [array] -or !$Manifest.files.Count -or $Manifest.files.Count -gt 4096 -or
        $Manifest.disks -isnot [array]) { throw 'Invalid Hyper-V export manifest' }
    $names = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    $exact = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    foreach ($file in $Manifest.files) {
        Assert-Fields $file @('path','bytes')
        [void](Get-ExportPath $Root $file.path)
        if ($file.bytes -isnot [long] -and $file.bytes -isnot [int] -or $file.bytes -lt 1 -or !$names.Add($file.path)) {
            throw 'Invalid or duplicate file in Hyper-V export'
        }
        [void]$exact.Add($file.path)
    }
    foreach ($file in $Manifest.files) {
        for ($path = $file.path; $path.Contains('/');) {
            $path = $path.Substring(0, $path.LastIndexOf('/'))
            if ($names.Contains($path)) { throw 'Hyper-V export file conflicts with a directory' }
        }
    }
    $disks = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    foreach ($disk in $Manifest.disks) {
        if (!$disk.StartsWith('Virtual Hard Disks/', [StringComparison]::Ordinal) -or !(Test-VhdPath $disk) -or
            !$exact.Contains($disk) -or !$disks.Add($disk)) { throw 'Hyper-V export omitted a virtual disk' }
    }
    if (!$exact.Contains($Manifest.configuration)) { throw 'Hyper-V export omitted its VM configuration' }
}

function Assert-ExportDisks([string] $Root, $Files) {
    $paths = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    foreach ($file in $Files | Where-Object { Test-VhdPath $_.path }) {
        [void]$paths.Add((Get-ExportPath $Root $file.path))
    }
    foreach ($path in $paths) {
        $vhd = Get-VHD -Path $path
        if ($vhd.ParentPath) {
            $parent = [string]$vhd.ParentPath
            if (![IO.Path]::IsPathRooted($parent)) { $parent = Join-Path ([IO.Path]::GetDirectoryName($path)) $parent }
            if (!$paths.Contains([IO.Path]::GetFullPath($parent))) { throw 'Hyper-V export has a disk parent outside the bundle' }
        }
    }
}

function Compare-Export([string] $Root, [string] $Configuration, [string] $Destination) {
    $request = @{
        Path = Get-ExportPath $Root $Configuration
        Copy = $true
        GenerateNewId = $true
        VirtualMachinePath = $Destination
        SnapshotFilePath = $Destination
        SmartPagingFilePath = $Destination
        VhdDestinationPath = $Destination
    }
    $disks = Join-Path $Root 'Virtual Hard Disks'
    if ([IO.Directory]::Exists($disks)) { $request.VhdSourcePath = $disks }
    return Compare-VM @request
}

function Get-ExportDiskList($Planned, $Files) {
    $paths = [Collections.Generic.Dictionary[string,string]]::new([StringComparer]::OrdinalIgnoreCase)
    foreach ($file in $Files | Where-Object { Test-VhdPath $_.path }) {
        $name = $file.path.Split('/')[-1]
        if ($paths.ContainsKey($name)) { throw 'Hyper-V export has ambiguous virtual disk names' }
        $paths.Add($name, $file.path)
    }
    foreach ($disk in @(Get-VirtualDisks $Planned)) {
        $name = [IO.Path]::GetFileName($disk.path)
        if (!$paths.ContainsKey($name)) { throw 'Hyper-V export omitted a configured virtual disk' }
        $paths[$name]
    }
}

function Write-Export($Subject, [string] $Stage, [IO.Stream] $OutputStream) {
    $vm = Get-ExactVm $Subject.identity
    Assert-SourceState $vm
    $before = @(Get-VirtualDisks $vm)
    $export = Join-Path $Stage 'export'
    [void][IO.Directory]::CreateDirectory($export)
    $opts = @{VM = $vm; Path = $export}
    if ([string]$vm.State -ceq 'Running') { $opts.CaptureLiveState = 'CaptureDataConsistentState' }
    Export-VM @opts | Out-Null
    $after = @(Get-VirtualDisks (Get-ExactVm $Subject.identity))
    if (($before | ConvertTo-Json -Compress) -cne ($after | ConvertTo-Json -Compress) -or
        (Get-HostIdentity) -cne $Subject.instance) { throw 'The Hyper-V host or VM disk configuration changed during export' }
    $roots = @([IO.DirectoryInfo]::new($export).EnumerateFileSystemInfos())
    if ($roots.Count -ne 1 -or !($roots[0].Attributes -band [IO.FileAttributes]::Directory) -or
        ($roots[0].Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw 'Expected one native Hyper-V export directory' }
    $root = $roots[0].FullName
    $files = @(Get-ExportFiles $root $root | Sort-Object { $_.path })
    $config = @($files | Where-Object { $_.path -ieq ('Virtual Machines/' + $Subject.identity + '.vmcx') })
    if ($config.Count -ne 1) { throw 'Hyper-V export omitted the original VM configuration' }
    Assert-ExportDisks $root $files
    $probe = New-PrivateDirectory $Stage
    $plan = Compare-Export $root $config[0].path $probe
    if (@($plan.Incompatibilities | Where-Object { $null -ne $_ -and $_.MessageId -ne 33012 }).Count) {
        throw 'Hyper-V could not validate the exported configuration'
    }
    $slots = @(Get-VirtualDisks $plan.VM | ForEach-Object slot | Sort-Object)
    if (($slots -join ',') -cne (@($before | ForEach-Object slot | Sort-Object) -join ',')) {
        throw 'Hyper-V export changed the virtual disk slots'
    }
    $disks = @(Get-ExportDiskList $plan.VM $files)
    $manifest = [pscustomobject]@{version = 1; host = $Subject.instance; vm = $Subject.identity; configuration = $config[0].path; disks = $disks; files = @($files | ForEach-Object { [pscustomobject]$_ })}
    Assert-Manifest $manifest $Subject $root
    Write-Record $OutputStream $manifest 1MB
    foreach ($file in $files) {
        $stream = [IO.File]::OpenRead((Get-ExportPath $root $file.path))
        try {
            if ($stream.Length -ne $file.bytes) { throw 'Hyper-V export changed before transfer' }
            $digest = Copy-Verified $stream $OutputStream $file.bytes
            $OutputStream.Write($digest, 0, $digest.Length)
        } finally { $stream.Dispose() }
    }
    $OutputStream.Flush()
}

function Read-Export($Request, [string] $Root, [IO.Stream] $InputStream) {
    if ($Request.bytes -isnot [long] -and $Request.bytes -isnot [int] -or $Request.bytes -le 0) {
        throw 'Invalid Hyper-V bundle size'
    }
    $headerLength = 0
    $manifest = Read-Record $InputStream 1MB ([ref]$headerLength)
    Assert-Manifest $manifest $Request.subject $Root
    [decimal]$maximumPayload = 0
    foreach ($file in $manifest.files) { $maximumPayload += [decimal]$file.bytes + 32 }
    if ($maximumPayload + $headerLength -ne $Request.bytes) {
        throw 'Hyper-V bundle size differs from its manifest'
    }
    foreach ($file in $manifest.files) {
        $full = Get-ExportPath $Root $file.path
        [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($full))
        $fileOutput = [IO.File]::Open($full, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
        try {
            $digest = Copy-Verified $InputStream $fileOutput $file.bytes
            $expected = Read-Exact $InputStream 32
            if ([Convert]::ToBase64String($digest) -cne [Convert]::ToBase64String($expected)) { throw 'Hyper-V export file digest mismatch' }
        } finally { $fileOutput.Dispose() }
    }
    Assert-End $InputStream
    Assert-ExportDisks $Root $manifest.files
    return $manifest
}

function Assert-Disconnected($Machine) {
    if (@(Get-VMNetworkAdapter -VM $Machine | Where-Object {
        $_.SwitchName -or ($_.PSObject.Properties['SwitchId'] -and $_.SwitchId -and ([Guid]$_.SwitchId) -ne [Guid]::Empty) -or
        ($_.PSObject.Properties['Connected'] -and $_.Connected)
    }).Count) {
        throw 'Hyper-V copy has a network adapter connected to a switch'
    }
}

function Assert-FreeName([string] $Name, [string] $OwnId) {
    if (@(Get-VM | Where-Object { $_.Name -ieq $Name -and $_.Id.ToString() -cne $OwnId }).Count) {
        throw 'Hyper-V copy name is already in use'
    }
}

function Restore-Export($Request, [string] $Stage, [string] $DestinationRoot, [IO.Stream] $InputStream) {
    $name = [string]$Request.destination
    if ($name -cnotmatch '\A[A-Za-z0-9][A-Za-z0-9_.-]{0,63}\z' -or $null -ne $Request.storage) {
        throw 'Invalid Hyper-V restore destination'
    }
    Assert-FreeName $name ''
    Assert-Reserve $Stage $Request.bytes
    $sameVolume = [IO.Path]::GetPathRoot($Stage) -ieq [IO.Path]::GetPathRoot($DestinationRoot)
    $required = [decimal]$Request.bytes
    if ($sameVolume) { $required *= 2 }
    Assert-Reserve $DestinationRoot $required
    $manifest = Read-Export $Request $Stage $InputStream
    $copyRoot = New-PrivateDirectory $DestinationRoot
    $preserve = $false
    $copyId = ''
    try {
        $report = Compare-Export $Stage $manifest.configuration $copyRoot
        $originalName = [string]$report.VM.Name
        $copyId = $report.VM.Id.ToString()
        if (!(Test-Id $copyId) -or $copyId -ceq $Request.subject.identity -or $name -ieq $originalName) {
            throw 'Hyper-V did not plan a distinct copy ID and name'
        }
        if (@(Get-VM | Where-Object { $_.Id.ToString() -ceq $copyId }).Count) { throw 'Hyper-V copy ID already exists' }
        $expected = @(Get-ExportDiskList $report.VM $manifest.files | Sort-Object)
        if (($expected -join "`n") -cne (@($manifest.disks | Sort-Object) -join "`n")) { throw 'Hyper-V restore disk list changed' }
        $adapters = @(Get-VMNetworkAdapter -VM $report.VM)
        if ($adapters.Count) { Disconnect-VMNetworkAdapter -VMNetworkAdapter $adapters | Out-Null }
        $report = Compare-VM -CompatibilityReport $report
        Assert-Disconnected $report.VM
        if (@($report.Incompatibilities | Where-Object { $null -ne $_ }).Count -or $report.VM.Id.ToString() -cne $copyId -or
            (Get-HostIdentity) -cne $Request.subject.instance) { throw 'Hyper-V compatibility or host identity changed' }
        Assert-FreeName $name ''
        $copy = Import-VM -CompatibilityReport $report
        if ($copy.Id.ToString() -cne $copyId -or !(Test-Under $copy.Path $DestinationRoot) -or
            ($copy.Path -ine $copyRoot -and !(Test-Under $copy.Path $copyRoot)) -or [string]$copy.State -cne 'Off') {
            throw 'Hyper-V did not import the expected stopped copy'
        }
        Assert-Disconnected $copy
        Set-VM -VM $copy -AutomaticStartAction Nothing | Out-Null
        Rename-VM -VM $copy -NewName $name | Out-Null
        $copy = Get-ExactVm $copyId
        Assert-FreeName $name $copyId
        Assert-Disconnected $copy
        $actual = @(Get-VirtualDisks $copy)
        if ($copy.Name -cne $name -or [string]$copy.State -cne 'Off' -or [string]$copy.AutomaticStartAction -cne 'Nothing' -or
            $actual.Count -ne $manifest.disks.Count -or (Get-HostIdentity) -cne $Request.subject.instance) {
            throw 'Hyper-V did not verify the expected stopped copy'
        }
        foreach ($disk in $actual) {
            if (!(Test-Under $disk.path $copyRoot) -or ![IO.File]::Exists($disk.path)) { throw 'Hyper-V copy refers to a disk outside its destination' }
        }
        $preserve = $true
        return @{status = 'restored'; identity = $copyId}
    } finally {
        if (!$preserve) {
            $remaining = @(Get-VM | Where-Object { $_.Id.ToString() -ceq $copyId })
            foreach ($copy in $remaining) {
                if ($copy.Path -ine $copyRoot -and !(Test-Under $copy.Path $copyRoot)) { throw 'Review a Hyper-V partial copy before retrying' }
                if ([string]$copy.State -cne 'Off') { Stop-VM -VM $copy -TurnOff -Confirm:$false | Out-Null }
                Remove-VM -VM $copy -Force | Out-Null
            }
            [IO.Directory]::Delete($copyRoot, $true)
        }
    }
}

function Invoke-AirgapHyperv([IO.Stream] $InputStream, [IO.Stream] $OutputStream) {
    $root = Get-PrivateRoot $Spool
    $request = Read-Record $InputStream 8192
    $fields = @('op','subject')
    if ($request.op -ceq 'restore') { $fields += @('destination','storage','bytes') }
    Assert-Fields $request $fields
    Assert-Fields $request.subject @('instance','object','identity','node')
    if ($request.subject.instance -cne (Get-HostIdentity) -or !(Test-Id $request.subject.identity) -or
        $request.subject.object -cne $request.subject.identity -or $null -ne $request.subject.node) {
        throw 'Wrong Hyper-V host or VM identity'
    }
    $lock = [IO.File]::Open((Join-Path $root '.airgap.lock'), [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)
    $stage = $null
    try {
        Assert-Reserve $root 0
        if ($request.op -ceq 'check') {
            Assert-End $InputStream
            $vm = Get-ExactVm $request.subject.identity
            Assert-SourceState $vm
            [void]@(Get-VirtualDisks $vm)
            Write-Record $OutputStream @{status = 'ready'} 8192
        } elseif ($request.op -ceq 'capture') {
            Assert-End $InputStream
            $stage = New-PrivateDirectory $root
            Write-Export $request.subject $stage $OutputStream
        } elseif ($request.op -ceq 'restore' -and $RestoreRoot) {
            $destination = Get-PrivateRoot $RestoreRoot
            if ($root -ieq $destination -or (Test-Under $root $destination) -or (Test-Under $destination $root)) {
                throw 'Use distinct Hyper-V staging and recovery directories'
            }
            $stage = New-PrivateDirectory $root
            $reply = Restore-Export $request $stage $destination $InputStream
            Write-Record $OutputStream $reply 8192
        } else { throw 'Unsupported Hyper-V request or restore is disabled' }
    } finally {
        try {
            if ($stage) { [IO.Directory]::Delete($stage, $true) }
        } finally { $lock.Dispose() }
    }
}

try {
    if ($env:SSH_ORIGINAL_COMMAND -cne 'airgap-native') { throw 'The request requires the restricted Hyper-V SSH key' }
    Import-Module Hyper-V -ErrorAction Stop
    $inputBytes = Open-RequestStream
    $outputBytes = [Console]::OpenStandardOutput()
    try {
        Invoke-AirgapHyperv $inputBytes $outputBytes
        $outputBytes.Flush()
    } finally { $inputBytes.Dispose() }
} catch {
    [Console]::Error.WriteLine('Hyper-V native request failed. Check the Hyper-V event log, host identity, storage and disk compatibility.')
    exit 1
}
