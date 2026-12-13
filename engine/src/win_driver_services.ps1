# On VMware, Windows can stage the drivers without creating their services.
# Use only the matching signed package already admitted to the Driver Store.
if (-not (Done)) {
    $packages = Get-WindowsDriver -Online
    Add-Type -Name DriverSetup -Namespace Airgap -MemberDefinition @'
[System.Runtime.InteropServices.DllImport("setupapi.dll", CharSet=System.Runtime.InteropServices.CharSet.Unicode, SetLastError=true)]
public static extern IntPtr SetupOpenInfFile(string path, IntPtr klass, uint style, IntPtr line);
[System.Runtime.InteropServices.DllImport("setupapi.dll", CharSet=System.Runtime.InteropServices.CharSet.Unicode, SetLastError=true)]
public static extern bool SetupInstallServicesFromInfSection(IntPtr inf, string section, uint flags);
[System.Runtime.InteropServices.DllImport("setupapi.dll")]
public static extern void SetupCloseInfFile(IntPtr inf);
'@
    foreach ($d in 'vioscsi','viostor','netkvm') {
        if (Test-Path -LiteralPath "$svc\$d") { continue }
        $found = @($packages | Where-Object {
            $_.ProviderName -eq 'Red Hat, Inc.' -and
            $_.OriginalFileName -like "$env:SystemRoot\System32\DriverStore\FileRepository\$d.inf_amd64_*\$d.inf"
        })
        if ($found.Count -ne 1) { Fail "$d has $($found.Count) matching staged packages, expected one" }
        $inf = $found[0].OriginalFileName
        foreach ($ext in 'cat','sys') {
            $file = [IO.Path]::ChangeExtension($inf, $ext)
            if ((Get-AuthenticodeSignature -LiteralPath $file).Status -ne 'Valid') { Fail "$d $ext signature invalid" }
        }
        $section = if ($d -eq 'netkvm') { 'kvmnet6.ndi.Services' } else { 'scsi_inst.Services' }
        $handle = [Airgap.DriverSetup]::SetupOpenInfFile($inf, [IntPtr]::Zero, 2, [IntPtr]::Zero)
        if ($handle -eq [IntPtr](-1)) { Fail "$d INF open failed ($([Runtime.InteropServices.Marshal]::GetLastWin32Error()))" }
        try {
            if (-not [Airgap.DriverSetup]::SetupInstallServicesFromInfSection($handle, $section, 0)) {
                $code = [Runtime.InteropServices.Marshal]::GetLastWin32Error()
                Fail "$d service install failed ($code)"
            }
        } finally { [Airgap.DriverSetup]::SetupCloseInfFile($handle) }
    }
}
