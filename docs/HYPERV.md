# Native Hyper-V backup and recovery

Airgap captures a Hyper-V VM through `Export-VM`. A running VM uses the production-checkpoint export mode. The bundle contains the VM configuration, checkpoint files and the complete exported virtual disk chains. Airgap verifies each file while receiving the bundle and reads back the committed point from the encrypted repository. [Microsoft Learn](https://learn.microsoft.com/windows-server/virtualization/hyper-v/deploy/export-and-import-virtual-machines), [Export-VM](https://learn.microsoft.com/powershell/module/hyper-v/export-vm)

## Provision the host

Use a Windows Hyper-V host with Windows PowerShell, the Hyper-V module, OpenSSH Server and a valid SMBIOS UUID. The receiver uses `Add-Type` to open the [standard input handle](https://learn.microsoft.com/windows/win32/api/processenv/nf-processenv-getstdhandle) as a binary stream. Check your PowerShell policy supports this before scheduling a backup. Give the dedicated SSH receiver account Hyper-V management access. Keep the script and SSH configuration writable only by host administrators. Give that account and Hyper-V write access to dedicated, private staging and recovery directories on local storage. Use separate directories and leave room for the export, and for both the extracted bundle and the copied VM during recovery.

Install [hyperv-native.ps1](../tools/hyperv-native.ps1) from the source tree or `/usr/share/airgap/hyperv-native.ps1` from a package that includes the receiver. Save it as `C:\ProgramData\Airgap\hyperv-native.ps1`. Restrict the dedicated account to public-key authentication and the following forced command. Grant that account's key access from the backup host. Use a separate SSH profile for the existing `Get-VM` inventory connection. [OpenSSH server configuration](https://learn.microsoft.com/windows-server/administration/OpenSSH/openssh-server-configuration)

```text
Match User airgap-native
    AuthenticationMethods publickey
    ForceCommand powershell.exe -NoLogo -NoProfile -NonInteractive -File C:/ProgramData/Airgap/hyperv-native.ps1 -Spool D:/Airgap-Spool -RestoreRoot E:/Airgap-Recovery
    DisableForwarding yes
    PermitTTY no
```

If your SSH configuration uses `AllowGroups`, include the receiver in an allowed group. The test account was a member of OpenSSH Users and Hyper-V Administrators. Verify that its key can run only the forced command. Upgrade the receiver on the Windows host when updating Airgap. An older script can stall during import over SSH even after the access test succeeds.

For a capture-only host, omit `-RestoreRoot` and keep `restore` disabled in the site connection. Verify the host keys for both SSH aliases through the normal inventory SSH setup on the backup server.

Under `console.inventory_connections` in the Airgap site file, provision a Hyper-V connection like this.

```json
{
  "hyperv-lab": {
    "platform": "hyperv",
    "address": "hyperv.example.test",
    "ssh": "hyperv-lab-inventory",
    "native": {
      "ssh": "hyperv-lab-receiver",
      "hyperv": {"restore": true}
    }
  }
}
```

Add or rescan that source in Inventory. Open a VM, choose Backup access and test Hyper-V native backup. If the host or VM identity check fails, verify the two aliases reach the same enrolled host, rescan, and reopen the VM. Select the native binding if the VM already has an assigned backup service.

## Run and recover

Use Back up system from Inventory for a single capture, or add the VM to a managed Jobs schedule. A stopped VM can be exported directly. For a failed running export, check the Hyper-V event log and the guest's production-checkpoint support. Attachments that an export cannot contain, including pass-through disks and attached external ISO media, must be removed before capture.

Open the VM's Recovery options or choose Native recovery points in Inventory. Verify the point or choose Restore as copy, enter a distinct name and confirm it. The receiver validates the bundle against the original host and VM identity, creates a separate copy with a new VM ID, and disconnects all planned network adapters before import. The copy is returned only after Airgap checks that it is off, disconnected, and configured to stay off on host startup. Existing VMs and recovery points are kept. [Compare-VM](https://learn.microsoft.com/powershell/module/hyper-v/compare-vm), [Import-VM](https://learn.microsoft.com/powershell/module/hyper-v/import-vm)

Open the restored copy in Hyper-V Manager using the ID from the receipt. If a restore reports an existing name, choose a different copy name. If the host loses power or the SSH request is interrupted during import, check for the stopped copy and the private `airgap-*` directory before retrying.

## Tested scope

The Windows Server 2025 test used Windows PowerShell 5.1, OpenSSH and a Linux guest with two virtual disks on a private switch. Both a stopped export and a production-checkpoint export restored as new, disconnected, stopped copies with automatic startup disabled. The running guest stayed up. Its restored data disk contained the write made after startup. The live round trip also passed with the dedicated forced-command account and the encrypted repository.

The automated tests cover host and VM identity, multi-buffer binary transfers, disk chains, truncated or corrupt requests and rollback. Rehearse with a disposable VM on your host to check its production-checkpoint support, account permissions and storage paths. The test did not exercise clustered Hyper-V hosts or application-specific recovery inside a Windows guest.
