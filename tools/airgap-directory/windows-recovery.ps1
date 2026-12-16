[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('Observe','Source','Apply','Contain','CheckMedia')][string]$Action,
    [Parameter(Mandatory)][string]$RequestPath,
    [Parameter(Mandatory)][string]$ResultPath
)

Set-StrictMode -Version 3
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
# Every operation names a reviewed DC explicitly. A pristine replacement has no
# default domain and the AD provider's automatic drive tries the wrong lookup.
$env:ADPS_LoadDefaultDrive = '0'
$stage = 'local identity and isolation'
$request = Get-Content -LiteralPath $RequestPath -Raw | ConvertFrom-Json
$target = $request.target
$isolation = $request.isolation
$domainSpec = $request.forest.domains.PSObject.Properties[$target.domain].Value

function Epoch([datetime]$instant) {
    return ([DateTimeOffset]$instant.ToUniversalTime()).ToUnixTimeSeconds()
}

function Save-Result($value) {
    $json = ConvertTo-Json -InputObject $value -Depth 12 -Compress
    [IO.File]::WriteAllText($ResultPath, $json, [Text.UTF8Encoding]::new($false))
}

function Mac($adapter) { return ($adapter.MacAddress -replace '[:-]', '').ToLowerInvariant() }

function DirectoryValue($table, [string]$name) {
    $prop = $table.PSObject.Properties[$name]
    if ($null -eq $prop) { throw 'The selected directory identity is absent' }
    return $prop.Value
}

function In-RecoveryNetwork([string]$address) {
    $expected = ([Net.IPAddress]::Parse($isolation.network)).GetAddressBytes()
    $actual = ([Net.IPAddress]::Parse($address)).GetAddressBytes()
    for ($index = 0; $index -lt $isolation.prefix; $index++) {
        $octet = [int][Math]::Floor($index / 8)
        $bit = 1 -shl (7 - ($index % 8))
        if (($expected[$octet] -band $bit) -ne ($actual[$octet] -band $bit)) { return $false }
    }
    return $true
}

function Media-Id {
    $drive = $target.method.point.format.volume.Substring(0,1)
    $partitions = @(Get-Partition -DriveLetter $drive)
    if ($partitions.Count -ne 1) { throw 'Recovery media must occupy a single partition' }
    $source = Get-Disk -Number $partitions[0].DiskNumber
    if (!$source.IsReadOnly -or $source.IsOffline -or $source.PartitionStyle -ne 'GPT' -or !($source.Guid) -or [guid]$source.Guid -eq [guid]::Empty) {
        throw 'Attach the Windows backup on a read-only GPT disk with a unique identifier'
    }
    $id = ([guid]$source.Guid).ToString('B')
    $listed = & "$env:SystemRoot\System32\wbadmin.exe" get disks | Out-String
    if ($LASTEXITCODE -ne 0 -or [regex]::Matches($listed, [regex]::Escape($id), 'IgnoreCase').Count -ne 1) {
        throw 'Windows Server Backup could not identify the media for disk exclusion'
    }
    return $id
}

function Local-Observation {
    $system = Get-CimInstance -ClassName Win32_ComputerSystem
    $hardware = if ("$($system.Manufacturer) $($system.Model)" -match 'hyper-v|virtual machine|vmware|qemu|virtualbox|kvm|xen') { 'virtual' } else { 'physical' }
    $uuid = ([Guid](Get-CimInstance -ClassName Win32_ComputerSystemProduct).UUID).ToString('D')
    $os = Get-CimInstance -ClassName Win32_OperatingSystem
    $winre = Test-Path -LiteralPath 'HKLM:\SYSTEM\CurrentControlSet\Control\MiniNT'
    # Stock recovery media with WinPE-PowerShell lacks the desktop NetTCPIP module.
    # With loopback alone, no physical or virtual link can reach another machine.
    $offline = $winre -and $request.step -eq 'bare-metal' -and !(Get-Command Get-NetAdapter -ErrorAction SilentlyContinue)
    if ($offline) {
        $interfaces = @([System.Net.NetworkInformation.NetworkInterface]::GetAllNetworkInterfaces())
        if ($interfaces.Count -eq 0 -or @($interfaces | Where-Object { $_.NetworkInterfaceType -ne 'Loopback' }).Count) {
            throw 'Disconnect network adapters or use WinRE media with the Windows networking cmdlets'
        }
        $nics = @()
    } else {
        $nics = @(Get-NetAdapter | Where-Object { $_.Status -eq 'Up' })
    }
    $network = @(
        foreach ($nic in $nics) {
            $addresses = @(Get-NetIPAddress -InterfaceIndex $nic.ifIndex)
            $dns = @(Get-DnsClientServerAddress -InterfaceIndex $nic.ifIndex -AddressFamily IPv4 | ForEach-Object { $_.ServerAddresses })
            @{ mac = (Mac $nic); addresses = @($addresses | Where-Object { $_.AddressFamily -eq 'IPv4' } | ForEach-Object { $_.IPAddress })
                dns = $dns; routable_ipv6 = @($addresses | Where-Object { $_.AddressFamily -eq 'IPv6' -and $_.IPAddress -notmatch '^fe80:|^::1$' }).Count -ne 0 }
        }
    )
    $routes = @(if (!$offline) { Get-NetRoute -PolicyStore ActiveStore })
    $default = @($routes | Where-Object { $_.DestinationPrefix -in @('0.0.0.0/0','::/0') }).Count -ne 0
    $expected = "$($isolation.network)/$($isolation.prefix)"
    $unexpected = @($routes | Where-Object {
        $_.DestinationPrefix -notin @($expected, '224.0.0.0/4', '255.255.255.255/32', '::1/128', 'ff00::/8') -and
        $_.DestinationPrefix -notmatch '^127\.|^fe80:' -and
        !($_.NextHop -eq '0.0.0.0' -and $_.DestinationPrefix -match '^([0-9.]+)/32$' -and (In-RecoveryNetwork $Matches[1]))
    }).Count -ne 0
    $emptyDisks = @()
    $otherDisks = $false
    $backupReadOnly = $false
    if ($request.step -eq 'bare-metal' -and $winre) {
        $sourceDisk = (Get-Partition -DriveLetter $target.method.point.format.volume.Substring(0,1)).DiskNumber
        $backupReadOnly = [bool](Get-Disk -Number $sourceDisk).IsReadOnly
        # Recreate only on the signed set. Reject even unrelated read-only data disks.
        $disks = @(Get-Disk | Where-Object { $_.Number -ne $sourceDisk })
        $emptyDisks = @($disks | Where-Object { $_.PartitionStyle -eq 'RAW' -and !$_.IsOffline -and !$_.IsReadOnly } | ForEach-Object { $_.UniqueId.Trim() })
        $otherDisks = $disks.Count -ne $emptyDisks.Count -or @($disks | Where-Object { $_.BusType -in @('USB','SD','1394') }).Count -ne 0 -or @($emptyDisks | Sort-Object -Unique).Count -ne $emptyDisks.Count
    }
    $observation = @{ observed_at = (Epoch ([datetime]::UtcNow)); machine_uuid = $uuid; hardware = $hardware; computer_name = $system.Name
        windows_server = $os.ProductType -in @(2,3); winre = $winre; domain_member = [bool]$system.PartOfDomain; dc = $os.ProductType -eq 2
        empty_disks = $emptyDisks; other_internal_disks = $otherDisks; backup_read_only = $backupReadOnly; network = $network; default_route = $default; unexpected_route = $unexpected
        source_answers = @(); proof = $null }
    if ($request.step -eq 'promote' -and $target.method.kind -eq 'replica') {
        Assert-Isolation $observation
        if ($observation.winre -or !$observation.windows_server -or $observation.domain_member -or $observation.dc -or $observation.computer_name -ine $target.computer_name) { throw 'Selected promotion target is not pristine' }
        $ip = DirectoryValue $isolation.peers $target.method.source
        $observation.source_answers = @(Resolve-DnsName -Name ($target.method.source + '.') -Type A -Server $ip -DnsOnly | Where-Object { $_.Type -eq 'A' } | ForEach-Object { $_.IPAddress })
    }
    return $observation
}

function Assert-Isolation($observation) {
    if ($observation.machine_uuid -ne $target.machine_uuid -or $observation.hardware -ne $target.hardware -or $observation.default_route -or $observation.unexpected_route) { throw 'Windows identity or network route does not match the selected isolated target' }
    if ($request.step -eq 'bare-metal') {
        if (!$observation.winre -or !$observation.backup_read_only -or $observation.other_internal_disks -or
            @($observation.empty_disks).Count -ne @($target.empty_disks).Count -or
            @(Compare-Object -ReferenceObject @($target.empty_disks) -DifferenceObject @($observation.empty_disks)).Count -ne 0) {
            throw 'WinRE did not find the signed empty disks'
        }
        if ($observation.network.Count -eq 0) { return }
    }
    if ($observation.network.Count -ne 1) { throw 'Only the reviewed isolated adapter may be active' }
    $nic = $observation.network[0]
    if ($nic.mac -ne $target.mac -or $nic.addresses.Count -ne 1 -or $nic.addresses[0] -ne $target.ipv4 -or $nic.routable_ipv6) { throw 'Unexpected recovery adapter or addressing' }
    $allowed = @($isolation.peers.PSObject.Properties.Value) + @($target.ipv4)
    if ($request.step -eq 'verify' -and $observation.dc) { $allowed += '127.0.0.1' }
    if (@($nic.dns | Where-Object { $_ -notin $allowed }).Count -ne 0) { throw 'Unexpected recovery DNS server' }
}

function Replication-Partners($name, $controller, $domain, $address) {
    # The AD cmdlet can omit DNS application partitions even with -Partition '*'.
    # Read the native local neighbors, including those replicas, without asking
    # an administrative session to delegate credentials to another controller.
    $ctx = [System.DirectoryServices.ActiveDirectory.DirectoryContext]::new('DirectoryServer', $name)
    $dc = [System.DirectoryServices.ActiveDirectory.DomainController]::GetDomainController($ctx)
    try {
        $configuration = (Get-ADRootDSE -Server $name).configurationNamingContext
        $identities = @{}
        foreach ($row in $dc.GetAllReplicationNeighbors()) {
            $peerName = $row.SourceServer.ToLowerInvariant()
            if (!$identities.ContainsKey($peerName)) {
                $selected = @($request.targets | Where-Object {
                    $hostName = if ($_.method.kind -eq 'replica') { "$($_.computer_name).$($_.domain)" } else { $_.method.point.controller }
                    $hostName -ieq $peerName
                })
                $ip = if ($selected.Count -eq 1) { $selected[0].ipv4 } else { DirectoryValue $isolation.peers $peerName }
                $answers = @(Resolve-DnsName -Name ($peerName + '.') -Type A -Server $address -DnsOnly | Where-Object { $_.Type -eq 'A' } | ForEach-Object { $_.IPAddress })
                if ($answers.Count -ne 1 -or $answers[0] -ne $ip) { throw 'Unexpected replication partner address' }
                $servers = @(Get-ADObject -Filter { objectClass -eq 'server' -and dNSHostName -eq $peerName } -SearchBase $configuration -Server $name -Properties serverReference)
                if ($servers.Count -ne 1) { throw 'Cannot identify the replication partner' }
                $ntds = Get-ADObject -Identity ('CN=NTDS Settings,' + $servers[0].DistinguishedName) -Server $name -Properties invocationId
                $reference = $servers[0].serverReference
                $directory = if (($reference -replace '^.*?,(?=DC=)', '') -ieq $domain.DistinguishedName) { $name }
                             elseif ($controller.IsGlobalCatalog) { "${name}:3268" }
                             else { throw 'A global catalog is required to verify a different domain' }
                $account = Get-ADComputer -Identity $reference -Server $directory -Properties dNSHostName
                if ($account.dNSHostName -ine $peerName) { throw 'Replication peer and computer account disagree' }
                $identities[$peerName] = @{ invocation = [Guid]$ntds.invocationId; guid = ([Guid]$account.ObjectGUID).ToString('D') }
            }
            $identity = $identities[$peerName]
            if ($row.SourceInvocationId -ne $identity.invocation) { throw 'Replication partner generation has changed' }
            $failureCount = [int]$row.ConsecutiveFailureCount
            if ($row.LastSyncResult -ne 0) { $failureCount = [Math]::Max($failureCount,1) }
            @{ controller = $peerName; guid = $identity.guid; naming_context = [string]$row.PartitionName
                last_success = (Epoch $row.LastSuccessfulSync); failures = $failureCount }
        }
    } finally { $dc.Dispose() }
}

function Forest-Root($name, $domain, $controller, $options) {
    # ADWS resolves Get-ADDomain relative to the controller's own domain,
    # even when asked for the root by its DNS name. Read the exact root
    # object on this same approved controller instead of following referrals.
    $rootDN = (Get-ADRootDSE -Server $name @options).rootDomainNamingContext
    $expected = 'DC=' + ($request.forest.dns_name -replace '\.', ',DC=')
    if ($rootDN -ine $expected) { throw 'Unexpected forest root naming context' }
    if ($domain.DistinguishedName -ieq $rootDN) { return $domain }
    if (!$controller.IsGlobalCatalog) { throw 'The child controller needs a local global catalog to confirm its forest' }
    $root = Get-ADObject -Identity $rootDN -Server "${name}:3268" @options
    if ($root.ObjectClass -ine 'domainDNS' -or $root.DistinguishedName -ine $rootDN) { throw 'Cannot verify the forest root domain' }
    return $root
}

function Candidate-Proof([switch]$Source) {
    Import-Module ActiveDirectory
    $name = if ($Source) { $target.method.source }
            elseif ($target.method.kind -eq 'replica') { "$($target.computer_name).$($target.domain)".ToLowerInvariant() }
            else { $target.method.point.controller }
    $address = if ($Source) { DirectoryValue $isolation.peers $name } else { $target.ipv4 }
    $domain = Get-ADDomain -Server $name
    $controller = Get-ADDomainController -Identity $name -Server $name
    $root = Forest-Root $name $domain $controller @{}
    $account = Get-ADComputer -Identity $controller.ComputerObjectDN -Server $name
    $shares = @(Get-SmbShare | ForEach-Object { $_.Name })
    # A restored DC can publish both shares while DFSR still waits for its
    # old partner. Check the current folder state even for an existing source.
    $sysvol = @(Get-CimInstance -Namespace 'root\MicrosoftDFS' -ClassName DfsrReplicatedFolderInfo -Filter "ReplicatedFolderName = 'SYSVOL Share'")
    $sysvolNormal = $sysvol.Count -eq 1 -and $sysvol[0].State -eq 4
    # Recovered targets must also have initialized SYSVOL during this plan.
    $recentSysvol = [bool]$Source
    if (!$Source) {
        $events = @(Get-WinEvent -FilterHashtable @{ LogName = 'DFS Replication'; Id = @(4602,4604) } -MaxEvents 100 -ErrorAction SilentlyContinue)
        $recentSysvol = @($events | Where-Object { (Epoch $_.TimeCreated) -ge $request.issued_at }).Count -ne 0
    }
    $records = @(Resolve-DnsName -Name ('_ldap._tcp.dc._msdcs.' + $target.domain + '.') -Type SRV -Server $address -DnsOnly)
    $dnsOk = @($records | Where-Object { $_.Type -eq 'SRV' -and $_.NameTarget.TrimEnd('.') -ieq $name }).Count -ne 0
    $diag = & "$env:SystemRoot\System32\dcdiag.exe" /q "/s:$name" /test:Advertising /test:SysVolCheck /test:NetLogons 2>&1
    $diagOk = $LASTEXITCODE -eq 0 -and @($diag | Where-Object { "$_".Trim() }).Count -eq 0
    $failures = @(Get-ADReplicationFailure -Target $name -Scope Server -EnumeratingServer $name)
    $partners = @(Replication-Partners $name $controller $domain $address)
    $dnsPartitions = @((Get-ADRootDSE -Server $name).namingContexts | Where-Object { $_ -match '^DC=(Domain|Forest)DnsZones,' })
    return @{ controller = $controller.HostName.ToLowerInvariant(); controller_guid = ([Guid]$account.ObjectGUID).ToString('D')
        domain_guid = ([Guid]$domain.ObjectGUID).ToString('D'); forest_guid = ([Guid]$root.ObjectGUID).ToString('D'); dns_ok = $dnsOk
        sysvol = ($shares -contains 'SYSVOL' -and $sysvolNormal -and $recentSysvol); netlogon = ($shares -contains 'NETLOGON'); dcdiag_ok = $diagOk
        writable = !$controller.IsReadOnly; failures = $failures.Count; partners = $partners; dns_partitions = $dnsPartitions }
}

try {
    $observed = Local-Observation
    if ($Action -eq 'CheckMedia') {
        if ($request.step -ne 'bare-metal') { throw 'Media check requires a bare-metal seed' }
        Assert-Isolation $observed
        Save-Result (Media-Id)
        exit 0
    }
    if ($Action -eq 'Source') {
        if ($target.method.kind -ne 'replica' -or !$observed.dc -or $observed.default_route -or $observed.unexpected_route -or
            $observed.network.Count -ne 1 -or $observed.computer_name -ine $target.method.source.Split('.')[0]) {
            throw 'This machine is not the isolated source controller'
        }
        $nic = $observed.network[0]
        $sourceIp = DirectoryValue $isolation.peers $target.method.source
        $allowed = @($isolation.peers.PSObject.Properties.Value) + @('127.0.0.1', $target.ipv4)
        if ($nic.addresses.Count -ne 1 -or $nic.addresses[0] -ne $sourceIp -or $nic.routable_ipv6 -or
            @($nic.dns | Where-Object { $_ -notin $allowed }).Count -ne 0) { throw 'Unexpected source address or DNS' }
        $stage = 'source replication evidence'
        Save-Result (Candidate-Proof -Source)
        exit 0
    }
    if ($Action -eq 'Contain') {
        if ($observed.machine_uuid -ne $target.machine_uuid -or $observed.hardware -ne $target.hardware) { throw 'Refusing to act on a different Windows machine' }
        if ($observed.winre -and $observed.network.Count -eq 0 -and !$observed.default_route -and !$observed.unexpected_route) {
            Save-Result @{ contained = $true }
            exit 0
        }
        $adapters = @(Get-NetAdapter | Where-Object { (Mac $_) -eq $target.mac })
        if ($adapters.Count -ne 1) { throw 'Cannot prove the selected recovery adapter' }
        if ($adapters[0].Status -eq 'Up') { $adapters[0] | Disable-NetAdapter -Confirm:$false }
        if (@(Get-NetAdapter | Where-Object { $_.Status -eq 'Up' }).Count -ne 0) { throw 'Other adapters are still active' }
        Save-Result @{ contained = $true }
        exit 0
    }
    if ($Action -eq 'Observe') {
        if ($request.step -eq 'verify' -and $observed.dc) {
            try { Assert-Isolation $observed; $observed.proof = Candidate-Proof } catch {
                Write-Warning "Could not verify directory health at adapter line $($_.InvocationInfo.ScriptLineNumber)."
                $observed.proof = $null
            }
        }
        $observed.observed_at = Epoch ([datetime]::UtcNow)
        Save-Result $observed
        exit 0
    }
    Assert-Isolation $observed
    if ($request.step -eq 'bare-metal' -and $target.method.kind -eq 'seed' -and $target.method.point.format.kind -eq 'bare-metal') {
        $stage = 'Windows bare-metal recovery'
        $point = $target.method.point.format
        $exclude = Media-Id
        if ($exclude -ne $request.media) { throw 'The backup disk changed after preflight' }
        Assert-Isolation (Local-Observation)
        & "$env:SystemRoot\System32\wbadmin.exe" start sysrecovery "-version:$($point.version)" "-backupTarget:$($point.volume)" "-machine:$($point.machine)" -restoreAllVolumes -recreateDisks "-excludeDisks:$exclude"
        if ($LASTEXITCODE -ne 0) { throw 'Native whole-server recovery failed' }
        Save-Result @{ applied = $true }
        exit 0
    }
    if ($request.step -ne 'promote' -or $target.method.kind -ne 'replica' -or $observed.winre -or !$observed.windows_server -or $observed.domain_member -or $observed.dc -or $observed.computer_name -ine $target.computer_name) { throw 'Native promotion requires the selected pristine Windows Server' }
    $source = $target.method.source
    if ($observed.source_answers.Count -ne 1 -or $observed.source_answers[0] -ne (DirectoryValue $isolation.peers $source)) { throw 'Selected source does not resolve to its authorized address' }
    $stage = 'local credential entry'
    # Keep all prompts on the same local console, including Server Core.
    $user = Read-Host 'Authorized promotion account for the isolated recovery domain (user@domain.example)'
    if ([string]::IsNullOrWhiteSpace($user)) { throw 'Promotion credential entry was canceled' }
    $password = Read-Host 'Directory promotion password' -AsSecureString
    if ($null -eq $password -or $password.Length -eq 0) { throw 'Promotion credential entry was canceled' }
    $credential = [pscredential]::new($user, $password)
    $dsrm = Read-Host 'Enter the DSRM password for the new domain controller' -AsSecureString
    if ($null -eq $dsrm -or $dsrm.Length -eq 0) { throw 'DSRM entry was canceled' }
    $stage = 'writable source identity'
    Import-Module ActiveDirectory
    $dc = Get-ADDomainController -Identity $source -Server $source -Credential $credential
    $sourceAccount = Get-ADComputer -Identity $dc.ComputerObjectDN -Server $source -Credential $credential
    $sourceDomain = Get-ADDomain -Server $source -Credential $credential
    $sourceRoot = Forest-Root $source $sourceDomain $dc @{ Credential = $credential }
    $expectedGuid = $target.method.source_guid
    if ($null -eq $expectedGuid) {
        $prior = @($request.targets | Where-Object { $_.id -in $target.dependencies -and $_.method.kind -eq 'seed' -and $_.method.point.controller -eq $source })
        if ($prior.Count -ne 1) { throw 'Cannot bind the selected recovered seed' }
        $expectedGuid = $prior[0].method.point.controller_guid
    }
    if ($dc.IsReadOnly -or ([Guid]$sourceAccount.ObjectGUID).ToString('D') -ne $expectedGuid -or
        ([Guid]$sourceDomain.ObjectGUID).ToString('D') -ne $domainSpec.directory_guid -or
        ([Guid]$sourceRoot.ObjectGUID).ToString('D') -ne $request.forest.directory_guid) { throw 'Selected replica has the wrong directory identity' }
    $stage = 'source replication health'
    if (@(Get-ADReplicationFailure -Target $source -Scope Server -EnumeratingServer $source -Credential $credential).Count -ne 0) { throw 'Selected replica reports a directory replication failure' }
    $stage = 'AD DS prerequisites'
    if (!(Get-WindowsFeature -Name AD-Domain-Services).Installed) {
        $feature = Install-WindowsFeature -Name AD-Domain-Services -IncludeManagementTools
        if (!$feature.Success -or $feature.RestartNeeded -eq 'Yes') { throw 'Windows AD DS prerequisite installation did not finish' }
    }
    Import-Module ADDSDeployment
    $parameters = @{ DomainName = $target.domain; ReplicationSourceDC = $source; Credential = $credential; SafeModeAdministratorPassword = $dsrm; InstallDns = $true }
    Assert-Isolation (Local-Observation)
    Test-ADDSDomainControllerInstallation @parameters | Out-Null
    $stage = 'domain controller promotion'
    Install-ADDSDomainController @parameters -NoRebootOnCompletion -Force | Out-Null
    Save-Result @{ applied = $true }
} catch {
    Write-Error "Windows recovery stopped during $stage at adapter line $($_.InvocationInfo.ScriptLineNumber). Review the local Windows recovery and directory event logs." -ErrorAction Continue
    exit 1
}
