#Requires -Version 5.1
#Requires -Modules ActiveDirectory
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidatePattern('^[A-Za-z0-9][A-Za-z0-9.-]+[A-Za-z0-9]$')]
    [string]$ForestDns,

    [string]$OutputPath
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Get-VerifiedVmwareBiosUuid {
    param([string]$DnsName, [string]$DomainName)

    $session = $null
    try {
        $session = New-CimSession -ComputerName $DnsName -Authentication Kerberos -OperationTimeoutSec 15
        $system = Get-CimInstance -CimSession $session -ClassName Win32_ComputerSystem -OperationTimeoutSec 15
        if ($system.Manufacturer -notmatch '^VMware, Inc\.?$' -or $system.Domain -ine $DomainName -or
            $system.DNSHostName -ine $DnsName.Split('.')[0] -or $system.DomainRole -notin @(4, 5)) {
            return $null
        }
        $cim = Get-CimInstance -CimSession $session -ClassName Win32_ComputerSystemProduct -OperationTimeoutSec 15
        $bios = Get-CimInstance -CimSession $session -ClassName Win32_BIOS -OperationTimeoutSec 15
        if ($bios.SerialNumber -notmatch '^VMware-[0-9a-f -]+$') {
            return $null
        }
        $raw = ($bios.SerialNumber.Substring(7) -replace '[ -]', '').ToLowerInvariant()
        if ($raw -notmatch '^[0-9a-f]{32}$' -or $raw -match '^(0{32}|f{32})$') {
            return $null
        }

        # SMBIOS may display the first three UUID fields in Windows byte order.
        $guest = [Guid]::Parse($cim.UUID)
        $littleEndian = ([BitConverter]::ToString($guest.ToByteArray()) -replace '-', '').ToLowerInvariant()
        if ($raw -ne $guest.ToString('N') -and $raw -ne $littleEndian) {
            return $null
        }
        return ([Guid]::ParseExact($raw, 'N')).ToString('D')
    } catch {
        return $null
    } finally {
        if ($null -ne $session) {
            Remove-CimSession -CimSession $session -ErrorAction SilentlyContinue
        }
    }
}

$observedAt = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
$forest = Get-ADForest -Identity $ForestDns -Server $ForestDns
if ($forest.RootDomain -ine $ForestDns) {
    throw 'The requested DNS name is not the discovered forest root.'
}
$root = Get-ADDomain -Identity $forest.RootDomain -Server $forest.RootDomain
$forestComplete = $true
$domains = @(
    foreach ($domainEntry in ($forest.Domains | Sort-Object -Unique)) {
        $domainName = ([string]$domainEntry).ToLowerInvariant()
        $controllerRows = @()
        $unresolved = @()
        $domainGuid = $null
        $parentDomain = $null
        $domainComplete = $true
        try {
            $identity = Get-ADDomain -Identity $domainName -Server $domainName
            $domainGuid = ([Guid]$identity.ObjectGUID).ToString('D')
            if ($identity.ParentDomain) {
                $parentDomain = ([string]$identity.ParentDomain).ToLowerInvariant()
            }
            $controllers = @(Get-ADDomainController -Filter * -Server $domainName)
            if ($controllers.Count -eq 0) {
                $domainComplete = $false
            }
            $controllerRows = @(
                foreach ($controller in ($controllers | Sort-Object HostName)) {
                    $hostname = ([string]$controller.HostName).ToLowerInvariant()
                    try {
                        $account = Get-ADComputer -Identity $controller.ComputerObjectDN -Server $domainName -Properties whenCreated
                        $directoryService = Get-ADObject -Identity $controller.NTDSSettingsObjectDN -Server $domainName -Properties whenCreated
                        if ($account.DNSHostName -ine $hostname -or $null -eq $account.ObjectGUID) {
                            throw 'Directory computer identity did not match.'
                        }
                        [ordered]@{
                            guid = ([Guid]$account.ObjectGUID).ToString('D')
                            dns_name = $hostname
                            read_only = [bool]$controller.IsReadOnly
                            created_at = [Math]::Max(
                                ([DateTimeOffset]$account.whenCreated).ToUnixTimeSeconds(),
                                ([DateTimeOffset]$directoryService.whenCreated).ToUnixTimeSeconds())
                            vmware_bios_uuid = Get-VerifiedVmwareBiosUuid -DnsName $hostname -DomainName $domainName
                        }
                    } catch {
                        $domainComplete = $false
                        if ($hostname) {
                            $unresolved += $hostname
                        }
                    }
                }
            )
        } catch {
            $domainComplete = $false
        }
        if (-not $domainComplete) {
            $forestComplete = $false
        }
        [ordered]@{
            dns_name = $domainName
            directory_guid = $domainGuid
            parent_dns_name = $parentDomain
            complete = $domainComplete
            controllers = $controllerRows
            unresolved = $unresolved
        }
    }
)

$result = [ordered]@{
    schema = 1
    dns_name = ([string]$forest.RootDomain).ToLowerInvariant()
    directory_guid = ([Guid]$root.ObjectGUID).ToString('D')
    observed_at = $observedAt
    complete = $forestComplete
    domains = $domains
} | ConvertTo-Json -Depth 6

if ($OutputPath) {
    $path = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputPath)
    [System.IO.File]::WriteAllText($path, $result, (New-Object System.Text.UTF8Encoding($false)))
} else {
    $result
}
