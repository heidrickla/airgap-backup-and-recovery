# Airgap Console operator guide

Sign in with your local Airgap administrator or an account in an allowed group. [Console setup](SETUP.md#connect-the-console) walks through both options. The screenshots use synthetic systems.

## Console navigation

| View | What to do |
|---|---|
| Overview | Start on Summary for backup progress, alerts and storage. Use VM backups for snapshot history and Active Directory recovery plans, Activity for schedules and requests, and Infrastructure for workers, transports and readers. |
| Inventory and Jobs | Enroll sources, review workload details and backup access, assign systems to jobs, and inspect the latest results and retries. |
| Back up, Recovery points and Restore | [Back up a system](#back-up-a-system) in one step, find a recovery point, or choose its verification and recovery actions. Open Restore for application recovery and cleanroom orchestration. |
| Storage and B2 archive | Manage the working repository and independent archive profiles in Storage. Inspect bucket use, stored versions and recovery listings in B2 archive. |
| Operations and Reports | Follow requests and open their logs in Operations. Review collected job, storage, workload, forest and replica evidence in Reports. |
| Configuration | Review approvals, inspect a repository workspace, export or prepare recovery settings, and select the maintenance schedule. |

On a phone, open the navigation menu to reach every view. In Inventory, select a workload and choose View details if the detail panel is hidden. Use Back to list to return to the workload list. Use the row menu for actions.

![Inventory with each system’s backup method, latest point and recovery actions for the selected VM](images/inventory.png)

## Back up a system

Open Back up. Choose the system, choose where its backups go, and press Back up now. Airgap picks the way that recovers the most and reads the least, and shows the reason, the schedule, how long copies are kept and what is left out before you press the button. It prefers ways that install nothing on the system. Change how lists the other ways that work.

The first backup runs at once and then repeats every night at a time that avoids your other jobs. You can change the time or choose to run it only when you press the button. When the first backup has finished, use Try getting a file back to check it.

The list says for each system when it was last backed up, or that its last backup failed, or that it is set up and has no backup yet. Each system gets one job, which Jobs lists as well. Coming back to Back up for the same system changes that job. If you added more systems to it in Jobs, change it there. More options for VMware VMs opens the earlier view with every VM and service job.

Setting up a disk or a network share ends with a backup and restore of a small test file. Restored files are not encrypted while they are prepared, so nobody but root may change them there. When others can write to the top folder of an NFS share, Airgap makes and uses a folder named `airgap` on it that only root can change. The NAS must let this server's root account write as root (`no_root_squash`). Some NFS servers do not list what they share. Type the exported folder then, such as `/export/backups`. On an SMB share the NAS decides who can change files. Give Airgap a share and a login that nobody else uses. A second place on the same machine as the first says so in the list, because both are lost together if that machine is.

![Back up page with a server and a backup disk chosen, the plan Airgap made for them and the Back up now button](images/start.png)

## Check which systems are backed up

Open Inventory and select All sources. Each row shows the system, its current state, the backup method and the latest recovery point. Search by system, job or method. The default view lists up to 50 systems together. Larger inventories open in pages of eight. Choose Show all for one continuous list or select Templates to view templates separately.

Inventory leaves out two kinds of machine that need no backup: vCenter's own vCLS machines, which vCenter recreates when a cluster needs them, and Airgap's own `airgap-proxy-<host IP>` machines, which Airgap creates again when a backup needs one. A job rule that selects a whole cluster or folder skips them too.

| What you want to check | What to look for |
|---|---|
| Which systems have backups? | Select With backup evidence. A VM disk backup, confirmed VM image, workstation backup, storage snapshot or native backup names the recovery method. |
| Which systems have only application or configuration data? | Select Service or configuration only. The Home Assistant job covers configuration history. The vCenter archive recovers the appliance. Neither provides a guest disk image. |
| Which jobs have yet to produce a matching point? | Select Assigned without a confirmed point. Open the job to see whether it is scheduled, running, paused or missing a result. |
| Which systems need attention? | Select No confirmed point to find gaps. Needs review also includes overdue points, stale evidence and uncertain matches. Refresh an unavailable source before deciding a system has no backup. |

To associate an existing service backup, an administrator selects Link to VM under Service backups without a VM link, chooses the exact guest, then reviews and saves the link. Check the source and guest identity, especially when a clone has a similar name. Select Edit VM link in the guest details to change or remove it. Linking changes how Airgap displays existing evidence. The VM backup jobs and their schedules stay as configured.

Latest point uses capture time where recorded. A workstation upload can finish hours later. A successful configuration sync can also leave the same revision in place. Open [Protection objectives](WORKLOAD-PROTECTION.md) to check age and retention separately. For example, a VM may have configuration history while its disk backup is still missing.

## Find a system and recover a point

- Select a system in Inventory to open its details and see its points, assigned jobs and backup access. Use the row menu or Shift+F10 for actions. In Overview, select a point count under Protected assets to open Restore for that system. Expand a system in Engine to see its older points, newest first.
- Use Recovery points to browse by backup type. From B2 archive, use Open in Restore for a point matched to an available recovery target. Opening a point selects it for review.
- To reconcile the total on Overview, open Recovery points. Add the number listed here to the older Home Assistant versions. Use Browse older Home Assistant versions to see those commits in Restore. The table and its filters also show VM images that are transferring, incomplete or missing a confirmed listing. Those entries count toward the filter results but join the recovery total only when the image is confirmed complete. Check the status of the selected point before relying on it for recovery.
- In Restore, pick a type and filter by VM or search for a run. Check the selected identifier before confirming. When a new backup arrives, the selection stays put. If the selected point is removed, select another point explicitly. Only requests tied to the exact point appear here. Operations keeps the broader action history.
- For an engine snapshot, Boot check tests the selected point on the isolated network. It cannot substitute the newest snapshot. The separate VM-level check tests the latest backup. A historical check leaves the scheduled alert state unchanged.
- For a Home Assistant file, search the current page or use Older and Newer. The first page lists up to 400 versions. Earlier pages contain up to 100. Latest starts again from the newest inventory. Review the diff before confirming a rollback by file path.

![Recovery points filtered to engine snapshots with storage locations and verification results](images/recovery-points.png)

![Restore workspace showing the selected point and available actions](images/restore.png)

### Recover an application or several dependent workloads

Open Restore > Single files to find a SQLite database in a local engine snapshot or a completed VM image stage. Use the guest file browser to open the SQLite workspace and export selected records to a separate database. See [SQLite application recovery](APPLICATION-RECOVERY.md).

To [review Active Directory recovery](DIRECTORY-RECOVERY.md#review-the-receipts), open Overview > VM backups > Recovery options. Under Active Directory recovery, enter a signed plan ID and choose Review plan. Restoration and replication checks run in the isolated Windows environment.

For ordered recovery at a different site, first enroll the origin and the isolated destination and save a plan in Inventory > Replication. In Restore > Cleanroom orchestration, choose New plan, add steps in dependency order and select an exact native VM point and unused destination for each recovery step. Validate the plan, then select Verify dry run. Another administrator reviews execution, resume or containment in Configuration > Approvals. Use Refresh evidence and Review evidence and action history to inspect the outcome. [Cleanroom orchestration](CLEANROOM.md), [cross-site replication](REPLICATION.md).

### Download a file from a VM

1. In Restore, open Single files and choose the system and recovery point. For a VM export still in B2, first open VM image, select a complete point and choose Stage. Wait for the download and verification to finish. Select Browse files on the staged copy. The copy also appears in Single files after the inventory refresh.
2. Check the VM, timestamp and disk. Select the disk that contains the guest OS. Choose Browse staged disk for an export, or Mount and browse for a local engine snapshot. A staged disk opens read-only for each request and closes automatically. A local engine mount stays open for faster browsing. Use Unmount when finished so storage cleanup can run.
3. Navigate folders with the directory links and breadcrumb. The search box filters only the current listing, which shows up to 5,000 entries. Download one regular file at a time. The upper limit is 16 GiB, with at least 1 GiB left free on the console volume. Download links expire after two hours.

A verified stage and its original receipt remain usable after the source export rotates out of B2. A missing receipt, a failed stage or an unsupported disk layout cannot be used for this browser. Guest inspection requires a filesystem that libguestfs recognizes on a single disk. For encrypted or multi-disk volumes, plan a full recovery. Discarding a stage removes the local copy. It leaves the backup in B2 intact.

## VM snapshot consistency

![Back up VMware VMs shows which VMs read only changes and different snapshot states for powered-off and running guests](images/backup.png)

In Back up and Inventory, a VM with changed block tracking disabled has a `Read only changes` button. Review the confirmation before turning it on. Changed block tracking (CBT) tells Airgap which disk areas need to be read. Consistency describes the source VM at capture time. Select the consistency badge in Back up or VM backups, or select a recovery point in Restore, to see the explanation.

| Label | What Airgap observed |
|---|---|
| Powered off | The source VM was off. A disk capture does not establish how the guest shut down. |
| Quiesced | VMware confirmed guest quiescing for the snapshot. |
| Crash-consistent | The VM was running and vCenter reported VMware Tools absent. |
| Tools stopped | The VM was running with Tools installed and stopped. |
| Quiesce failed | The request failed or VMware reported that the snapshot was taken without quiescing. |
| Suspended | The source VM was suspended. This disk backup excludes memory. |
| Not quiesced | Airgap could not confirm a more specific state. Legacy `crash` and `crash-consistent` values also use this label. |
| Not recorded | The point has no recognized consistency record. |

Older points keep their original manifests. An administrator with verified vCenter events may add a read-only `snapshot-power.json` beside `runs.jsonl`. Schema 1 has a `points` object keyed by exact snapshot name. Each entry needs `source` set to `vcenter-events`, the matching `vm` and `run`, and UTC epoch seconds for `powered_off_at` and `checked_through`. Check the complete event interval for a later power change before adding evidence. Only successful legacy VM captures fully covered by that interval can display Powered off. Removing the file restores the original display. Current inventory power never changes a point’s label.

The timeline under the snapshot history has one row for each VM and workstation, and for each of the vCenter appliance, the Home Assistant configuration and the root certificate authority that this server backs up. Select a point to open it in Restore. When a workstation is busy or its report is out of date, its points open in Recovery points, which gives the reason.

![Expanded snapshot history with the recovery menu open, boot status and a 30-day timeline with VM and workstation rows](images/snapshot-history.png)

Add a system and Add a destination open on the same page. Airgap finds out what answers at an address, shows its identity for you to accept and then asks for a login. Change or remove a system, below the list, takes a connected system off again. Type its name to confirm. A Linux server asks for a login once more, first the user name and then what the server wants from that user, because Airgap also removes its own access there. Remove a destination works the same way. Backups are kept in both cases. When the only job that uses the system is the one Back up made for it, that job is stopped and deleted in the same step. Any other job has to be changed first, and the page links to it.

A VM and the Linux server inside it become one system with both ways to back it up when both show the same hardware id. An address alone does not join them, since another machine can have it by now. Without a match there are two rows, and each backs up its own machine. Connections from the site file are still joined by address.

A step that needs a login or an identity to be accepted waits up to 3 minutes. Stop ends it. If you reload the page meanwhile, it shows the open question again.

Choose a Backblaze B2 destination to keep a second copy away from this server. The backup is written on this server first. When it finishes, Airgap copies that system's recovery points to B2 and tries again by itself if the copy fails. A failed copy does not make the backup itself fail, and the points stay on this server until they are copied. When B2 is the only destination, Airgap makes a working copy on this server's own disk with the most room and leaves at least 15 GB or a tenth of the disk free. The plan names the place before you press the button.

A second disk or network share works the same way. Backups go to the first one, and each finished backup is copied to the other. Only data the second place lacks is written there. If it is switched off, the backup still succeeds, and the copy is made once the place is back. The copy keeps backups by the same rules as the first place, and never drops one that the first place still has. The second place must be other storage than the first: Airgap refuses the same share under another name or address, and an exact copy of a disk in use.

If the first disk or share is lost, open Remove a destination and choose Use its copy or remove beside the second one. Type its name to confirm. Airgap first reads every backup on the copy, which can take hours, and changes nothing if none can be restored. Otherwise it restores from the copy from then on, and new backups go there. The page says how many backups can be restored, names the damaged ones, and counts those that had not been copied yet. Airgap refuses this while the first place still works. If this server stops halfway, the jobs follow the change by themselves after the restart.

For a computer that is often off or away, open Change or remove a system and select that option. Airgap then offers to install its backup program on the computer, which sends backups to Backblaze B2 by itself. See [Computers that are often off](LINUX-SERVER.md#computers-that-are-often-off).

## Remove a deleted system from the list

vCenter keeps listing a VM after its files are gone. Inventory shows the name from its path and says that the files are missing. Select it and choose Remove from this list. The system leaves the list, the counts and the reports. Airgap does not touch the VM or its backups. The job that Back up made for this system alone is deleted with it, after you confirm. If another job names the system, Airgap refuses and links to that job.

Show removed systems, below the list, brings a system back.

## Discover a server

Open Inventory and select Add server. Pick a platform and a configured connection. Check connection previews the inventory and counts the systems with a configured backup route. Import inventory saves the discovered systems. For cloud, tenant and export sources, configure the connection and permitted workloads on the backup server before importing. On platforms that offer New address, use it with Register server to save the address ahead of provisioning. Match the connection ID, platform and address in the site file, then select Rescan.

Inventory displays source and workload state, backup routes and known recovery points. Use Backup access on the selected workload to test its binding. Use Manage jobs to assign it to a backup job. Check the [workload catalog](WORKLOAD-CATALOG.md) and the prerequisites for [native capture](NATIVE.md), [cloud workloads](CLOUD.md) or [export-based workloads](EXPORTS.md) before selecting a protection route.

For a Linux server, choose Physical server or workstation, then New address. For example, register `files.example.org` with the short name `files`. Open Connection setup on the saved source for an example that uses your address and ID. Configure [SSH inventory](#ssh-inventory) and select Rescan. Registration saves the address. A successful rescan confirms discovery. Choose a backup route and test access before scheduling a job.

### Connect a hypervisor by login

Enter the address of a vCenter, a standalone ESXi host or a Proxmox VE server. Airgap finds out which it is and shows the fingerprint of its certificate. Compare it with the one the system shows, accept it, then enter a login. From then on Airgap talks only to a system that shows that certificate. After the certificate is renewed, remove the system and add it again.

| System | What Airgap makes there | What it saves on the backup server |
|---|---|---|
| vCenter | A single sign-on user `airgap-<id>` and a role `Airgap backup <id>` with [the privileges below](#what-airgap-may-do-on-vmware) on the whole inventory | The login of that user |
| ESXi | A local user and a role with the same names and privileges | The login of that user |
| Proxmox VE | A user `airgap-<id>@pve` with a token, a role `AirgapAudit-<id>` with VM.Audit, Sys.Audit and Datastore.Audit, and Airgap's program in `/var/lib/airgap/<id>` on each node, started by one restricted SSH key | The token and the private key. The password you enter is used once |

If your login may not make accounts, Airgap asks before it keeps anything else. On VMware it would keep the login you entered, with its password. On Proxmox it would keep a token that can do what the login can. Without your yes nothing is connected. Airgap never keeps access as an administrator, whatever its name. It asks the system whether your login may change permissions: `Authorization.ModifyPermissions` at the top of the inventory on VMware, `Permissions.Modify` on `/` on Proxmox. If it may, or if the system does not say, nothing is connected and you read why Airgap could not make its own account. Solve that, or make a login there with only the privileges Airgap needs and enter that one. For VMware they are [the ones below](#what-airgap-may-do-on-vmware), for Proxmox the role PVEAuditor.

Only `root@pam` can put the program on Proxmox. Any other login lists the machines without backing them up. It also needs SSH with a password for root while you add the system. Airgap first shows the SSH key of the server, and sends the password there only after you accept that key. The server shows its own with `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub`.

Airgap writes down what it is about to make on a system before it makes it. If something goes wrong and it cannot take everything back, it says what is still there. Connect the system again and Airgap takes that off first.

The result gives the number of machines found and, for each one that cannot be backed up over this connection, the reason and what to do. A machine that can be backed up uses the [native route](NATIVE.md) with settings from the connection.

To put a machine back, open one of its points under Recovery points, choose Restore and enter a new name, or an unused machine number on Proxmox. On VMware, Airgap uses the host and storage of the original if they have room, and otherwise the connected host and storage with the most free space. The copy is a new machine in the datacenter's top folder, switched off and with its network adapters disconnected. Check it, then connect the adapters and start it in VMware. Airgap never changes or replaces the original.

A machine that starts with UEFI is backed up with its boot entries and Secure Boot setting, and gets them back. A machine with a virtual TPM cannot be backed up this way, because VMware locks the TPM with a key that stays in VMware.

A CD or floppy drive that holds a disc image comes back empty. The image itself is not part of the backup.

#### govc

Airgap reaches VMware with the program `govc`, which no distribution has a package for. When you add a vCenter or an ESXi host here and the backup server has no `govc`, Airgap gets it before it asks for a password or makes anything on the system. The page shows the step, the address and the size. Airgap fetches version 0.55.1 (18 MB) from the [official release](https://github.com/vmware/govmomi/releases/tag/v0.55.1), checks it against a checksum in Airgap's own code and puts the one program at `/usr/local/bin/govc`. A `govc` that is already there is never replaced or updated.

Only adding a system does that. If the backup server has no internet access, or if VMware is connected in the site file only, install it yourself: download [govc_Linux_x86_64.tar.gz](https://github.com/vmware/govmomi/releases/download/v0.55.1/govc_Linux_x86_64.tar.gz), unpack it and run `sudo install -m 0755 govc /usr/local/bin/govc` on the backup server. `sudo airgap-console setup --check` says so when the site file names a VMware system and `govc` is missing.

#### What Airgap may do on VMware

| For | Privileges |
|---|---|
| Backup | VApp.Export, VirtualMachine.State.CreateSnapshot, VirtualMachine.State.RemoveSnapshot |
| Backup and restore of UEFI settings | Datastore.Browse, Datastore.FileManagement |
| Restore | VApp.Import, Datastore.AllocateSpace, Network.Assign, Resource.AssignVMToPool, VirtualMachine.Inventory.Create, VirtualMachine.Config.AddNewDisk, VirtualMachine.Config.AdvancedConfig, VirtualMachine.Config.EditDevice, VirtualMachine.Config.Settings |

VMware has no narrower privilege for reading the UEFI file, so Airgap's user can also change and delete files on the datastores, and change settings of machines. It cannot start or stop a machine or make other accounts. Whoever controls the backup server has the same access. If you enter a login that may not make accounts, give it the same privileges.

vCenter lets passwords expire, after 90 days unless changed. When that applies to Airgap's user, the result and the system's page in Inventory name the day, counted from when you added the system. Backups of the system stop on that day. On the vCenter appliance, `/usr/lib/vmware-vmafd/bin/dir-cli user modify --account airgap-<id> --password-never-expires` turns it off for this user alone.

Removing the system takes off what Airgap made there. On Proxmox the nodes do that themselves. For VMware, Airgap asks for a login that may remove accounts. What it cannot reach, it names. Remove that by hand, or connect the system again and remove it while it is on.

### Site connections

Use only the entries you need from this example. For a Linux server over SSH, keep your existing settings and add its entry under `console.inventory_connections`. Skip the VMware settings.

Merge the example keys into `/etc/airgap/site.json`. Change the sample addresses, connection IDs, credential names, and service mappings to match the backup server's configuration. The top-level `vcenter_fqdn` defines the built-in `primary` connection. Save additional connections under `console.inventory_connections`.

```json
{
  "vcenter_fqdn": "vcenter.example.test",
  "console": {
    "ca_bundle": "/etc/airgap/site-ca.pem",
    "inventory_connections": {
      "secondary-vcenter": {
        "platform": "vcenter",
        "address": "secondary-vcenter.example.test",
        "credential": "SECONDARY_VCENTER",
        "jobs": {"vm-42": "airgap-inventory-secondary-db"},
        "ca_bundle": "/etc/airgap/site-ca.pem"
      },
      "standalone-esxi": {
        "platform": "esxi",
        "address": "esxi.example.test",
        "credential": "ESXI_INVENTORY",
        "jobs": {"42": "airgap-inventory-edge-db"},
        "ca_bundle": "/etc/airgap/site-ca.pem"
      },
      "docker-lab": {
        "platform": "docker",
        "address": "docker.example.test",
        "ssh": "inventory-docker"
      },
      "proxmox-lab": {
        "platform": "proxmox",
        "address": "proxmox.example.test",
        "ssh": "inventory-proxmox"
      },
      "hyperv-lab": {
        "platform": "hyperv",
        "address": "hyperv.example.test",
        "ssh": "inventory-hyperv"
      },
      "files": {
        "platform": "server",
        "address": "files.example.test",
        "ssh": "inventory-files",
        "jobs": {"server": "airgap-inventory-files"}
      }
    }
  }
}
```

VMware discovery needs [`govc`](#govc) on the backup server. Provision `VCENTER_USERNAME` and `VCENTER_PASSWORD` for the built-in connection. Each other VMware credential prefix names a matching `_USERNAME` and `_PASSWORD`, such as `ESXI_INVENTORY_USERNAME` and `ESXI_INVENTORY_PASSWORD`. Deliver the values through the backup server's credential configuration. The configured CA bundle must trust the endpoint certificate. A connection without its own `ca_bundle` uses system certificate trust.

Eligible VMs discovered through `primary` can use the built-in vCenter backup account. On a secondary vCenter or standalone ESXi host, configure the [native VMware connection](NATIVE.md#additional-vcenter-and-standalone-esxi). In Inventory, select the VM, open Backup access, choose its native profile and select Save and test. Other platforms have their own [capture methods](WORKLOAD-CATALOG.md#choose-a-recovery-method).

For a service-based backup, map the discovered object ID to its installed service in the connection's `jobs` field. View the ID under `Identity and connection` on the object's Inventory page. Use the service name without `.service`. Mapped services have names beginning with `airgap-inventory-` and use `Type=oneshot`. Bind each service to the intended workload and its own backup credentials.

Use the exact ID shown by the endpoint, such as `vm-42` or `42`. The example services must independently verify the intended endpoint and VM UUID and report success only after a verified backup. The service owns the recovery artifacts. A service exit alone cannot tell Airgap which native recovery point to display. Keep identical VM names on different endpoints in separate histories.

### SSH inventory

Define the aliases used by `ssh` in `/etc/airgap/inventory_ssh_config` on the backup server. Pin each host key in the configured known-hosts file. Give the collection account access to the discovery commands for its platform. This example defines one alias. Repeat it for each SSH source with the corresponding host, account, key, and host-key entry.

```sshconfig
Host inventory-docker
    HostName docker.example.test
    User airgap-inventory
    IdentityFile /etc/airgap/keys/inventory-docker
    IdentitiesOnly yes
    UserKnownHostsFile /etc/airgap/inventory_known_hosts
```

| Platform | Discovery on the source | IDs used in service mappings |
|---|---|---|
| Docker | The Docker CLI lists running and stopped containers. The collection account needs access to the Docker daemon. | Full container ID in lowercase |
| Proxmox VE | Perl with `JSON::PP` and `/usr/bin/pvesh` read `/cluster/status` and `/cluster/resources` for nodes, QEMU VMs, and LXC containers. | `qemu:100` or `lxc:101`. Backup also requires a reported guest UID. Proxmox VE 9.3 assigns one when a guest is created or when an upgraded node first writes an existing guest's configuration. |
| Hyper-V | Windows PowerShell runs `Get-VM` on a Windows host with the Hyper-V module. [Native backup and recovery](HYPERV.md) uses the enrolled host and VM GUIDs. | VM GUID in lowercase |
| Physical server | A shell runs `uname -n` and `uname -sr`. | `server` |

On the backup server, the read-only CLI probe prints counts by object kind for a configured connection. Run it in the backup service context when the connection requires service credentials.

```sh
airgap-console inventory-probe docker-lab
```

### Workstation

Configure the workstation's ZFS roots, backup service and protected B2 credentials. Install the progress reporter even when the workstation runs on its own schedule. Use the guide for its local configuration and credentials. [Workstation backup configuration](SETUP.md#workstation-backups) · [Workstation credential setup](ENGINE.md#workstation-design-limits)

Add the short host ID and label to `/etc/airgap-console/console.json` on the backup server.

```json
{
  "backup_progress_hosts": {
    "workstation-a": "Workstation A"
  }
}
```

On the workstation, periodically run `airgap-console backup-progress observe airgap-engine-tree-backup.service`. Deliver its output through a site-managed authenticated channel to `airgap-console backup-progress receive /var/lib/airgap-backup-progress/workstation-a/status.json` on the backup server. Allow the receiving account to write only its source directory. Add the resulting `report-workstation-a` connection under `Physical server or workstation` in `Inventory`.

For the current receiver, use `backup-progress observe-rollup` to include [verified map and retention evidence](SYNTHETIC-FULLS.md#upgrade-an-existing-workstation). Upgrade the server first.

To submit backups, scrubs, roll-ups and restores from the Console, add a separate control alias for that host under `console.workstation_controls` in `/etc/airgap/site.json`.

```json
{
  "console": {
    "workstation_controls": {
      "workstation-a": "control-workstation-a"
    }
  }
}
```

Define `control-workstation-a` in `/etc/airgap/inventory_ssh_config`. On the workstation, use a dedicated restricted SSH key with the forced command `/usr/bin/airgap-console workstation-request` on a packaged host. The receiver requires root and the SSH request name `airgap-workstation`. Keep the tree backup and scrub services and the encrypted `airgap-workstation-b2.json` and `airgap-workstation-store-key` credentials on the workstation.

For attributable results, upgrade the backup server's report receiver before the workstation's reporter. Install [the request service template](../etc/systemd/system/airgap-workstation-request@.service) alongside the existing scheduled service. Match the writer binary and resource limits to the host. Keep the scheduled service for normal timer runs. The reporter must be able to read the writer's system journal. Only a verified transaction tied to the matching workstation request can complete the member. When an older workstation reports a newer point without a matching receipt, review it as an observed point. To enable one-time independent backups from Inventory, install the [independent request template and current receiver](WORKSTATION-INDEPENDENT-BACKUP.md).

#### Check delivery without starting a backup

1. On the backup server, read the report twice, allowing one reporting interval between reads. Adjust the host ID to match your configuration. The update fields can be empty before the worker's first maintenance check.

   ```sh
   report=/var/lib/airgap-backup-progress/workstation-a/status.json
   jq '{observed_at, request_template: (.request_receipts // false), runs: [.committed_points[]?.run], update: (.updates | {role, state, release_sequence, updated_at})}' "$report"
   ```

2. Check that `observed_at` advances. In Recovery points, select Workstations and match the run IDs. An idle workstation can still have recovery points. The template flag only indicates support for request receipts. A specific job needs its own matching receipt.
3. If the time stops advancing, check the reporter timer, the service exit status, its access to the system journal and the authenticated delivery path. Compare the service duration with its timeout. If the time advances but a point is missing, check that the reporter watches the right writer service and that its commit is still in the journal.
4. For [signed maintenance](UPDATES.md#check-the-result-and-recover), compare the worker’s `airgap-engine updates status` output with the received `update` fields. Look for that worker and its last result under Configuration, Software updates. If the status file is current but the worker is absent from the console, check that you imported its `report-` connection in Inventory.

#### Match a workstation capture across views

Match the run ID first. Its first two fields give the original capture time in UTC. Inventory and Recovery points display that time in the backup server’s own time zone, and name it. This example is from a server in U.S. Central time. Engine and Restore label workstation captures in UTC. For example, `20261117-013008-6000e755` means 17 November at 01:30:08 UTC, which was 16 November at 19:30:08 CST. Both dates identify the same recovery point.

In Inventory, select the workstation and check the run under Recovery point. In `Export JSON`, `latest_point` is the latest known capture in Unix seconds. An invalid capture date displays as unknown and exports as `null` if no capture date is known. The writer can publish hours after capture. Its commit time and the reporter’s `observed_at` show when those events happened. Neither restarts the [retention period](SYNTHETIC-FULLS.md#choose-an-operation).

#### Start a workstation operation

Console submissions require a current, idle workstation report. `Scrub latest` checks the latest committed workstation recovery point. To recover files, select a point and enter one to sixteen distinct relative paths beginning with the backup root name, such as `files/Documents/report.pdf`. The workstation stages them under `/var/lib/airgap-engine/workstation-restores/` in a private directory named for the request. Retrieve them on the workstation.

### Native storage sources

On the backup server, provision the driver's tools and access to the live source. Open `Inventory` and select `Add storage`. Choose the storage API and enter a unique backup name and the live target. Enrollment reads the source identity. Start a backup or add the source to a job after enrollment.

| Storage API | Live target example | Requirement and capture |
|---|---|---|
| Ceph RBD | `vm-rbd/vm-101-disk-0` | The dedicated `client.airgap` identity can read the cluster and pool IDs and manage temporary snapshots in the source pool. Airgap reads the snapshot through a read-only kernel RBD mapping. |
| CephFS | `/mnt/cephfs/projects` | Subtree on a read-write kernel CephFS mount with snapshot access. Airgap captures regular files from the temporary subtree snapshot. |
| LVM thin | `vg01/guest-101` | Active thin logical volume with room for a temporary snapshot. Airgap captures a crash-consistent volume image. |
| ZFS filesystem | `tank/documents` | Mounted filesystem dataset. Airgap captures regular files from a temporary snapshot. |

For RBD, install the Ceph tools on the backup server and configure `client.airgap` with `/etc/ceph/ceph.conf`. Keep the keyring private to the backup service. An administrator's shell can reach a cluster that the backup service cannot. Check the service identity with `ceph --conf /etc/ceph/ceph.conf --name client.airgap fsid --format json`, then use `airgap-engine storage-probe rbd vm-rbd/vm-101-disk-0` with your pool and image. Neither check creates a snapshot.

Use `Replace source` when moving the same backup name and job memberships to a different logical volume. Review the replacement identity and type the existing label to confirm. The replacement gets a full first backup. Earlier points remain available. A physical drive replacement within the same logical volume needs no change in Airgap.

### Access and discovery checks

| What you see | What to check |
|---|---|
| Waiting for a matching site connection | Check the saved short name (the connection ID), address, and platform against `console.inventory_connections`, then rescan. |
| Discovery failed | Check the endpoint, service account, trusted CA or pinned SSH host key, and access to the platform's discovery commands. For VMware, check that the credential prefix resolves to the backup service's username and password. |
| Proxmox guest listed without a UID | Rescan after the guest has a provider-assigned UID. Airgap can display its inventory while the backup route is blocked. |
| No backup route | In Backup access, check the native profile or the mapped service and select Save and test. On the primary vCenter, check the VM identity and unique name. For a workstation, check the control alias. |
| Backup access is limited | Read each check. The primary VMware profile tests the selected VM identity, effective snapshot, disk read, clone, and CBT privileges, and datastore browse. For a mapped service, the check confirms a loaded, idle one-shot unit. A backup run establishes whether the service's own provider permissions suffice. For native storage, a backup run checks snapshot creation and cleanup. |
| Workstation unavailable | Check the reporter, control alias, forced command, and local services. Wait for a fresh, idle report before submitting a backup, scrub, or restore. |
| Inventory is stale | Select `Rescan` after fixing the connection. The last good list remains visible until discovery succeeds. |

`Test access` checks the currently assigned profile. Choose another profile and use `Save and test` to change the binding after a successful check. These checks read connection and permission evidence without starting a backup.

## Schedule and run a backup job

While a job is active, Jobs and Inventory show `Running`. When it finishes, the Jobs list shows the latest result and the schedule state again. The schedule stays in place throughout the run.

Open `Jobs` and select `New backup job`. Enter a name and select one or more eligible systems. A managed job can combine primary-vCenter VMs, [native workloads](NATIVE.md), [Hyper-V guests](HYPERV.md), mapped backup services, controlled workstations and native storage sources. Choose an optional schedule and review the changes. A job without a schedule runs on demand. Timers that come with the package but were never turned on, used or given a system wait behind `Show unused jobs`. Use [automatic membership](MEMBERSHIP.md) to include VMs by vCenter cluster, folder or tag and review exclusions before saving.

Use `Edit` to change an existing job. A schedule specifies days, time, time zone, and optional repetition. Managed and engine jobs offer VMware transport, virtual-disk reader, and whole-disk hash settings. VMware image export jobs take eligible VMware members. Installed service jobs take their workload and destination settings from the service and expose schedule controls. `Run now` starts a fresh run. Use `Pause` or `Resume` to change the schedule. `Clone` starts a managed job with its schedule paused. Removing a system or job keeps its recovery points.

The backup window starts with the run. Set it to 1–1,440 minutes. The default is 240 minutes. Airgap turns on `airgap-job-retry.timer` when you save a job. It checks once a minute for missing members and for copies still to be made. Within the window it retries eligible missing members, such as a system that was unreachable. A paused schedule stops automatic catch-up for its scheduled runs. Airgap continues checking queued workstation backups for a commit. An accepted request alone is shown as queued. A missed member remains visible until Airgap records a successful backup for that system.

To retry a recorded failure or miss, open `Latest result` and choose `Retry unsuccessful systems`. Select the eligible members, choose `Review retry`, and confirm with `Retry now`. Manual retry uses the reviewed run and the current job membership. It can run after the automatic window ends and leaves completed members and the schedule in place. A member with an unresolved submission is held for completion evidence. Follow `Latest result` and open its recovery point or retry receipt when available.

If a worker stops after dispatch could have started, the affected system shows `Outcome unknown`. Review the workload and its receipt. Airgap excludes it from automatic and manual retries for that run while the outcome is unknown. A later scheduled run can protect it again. A member whose dispatch never began stays eligible for a retry.

A VM added to the daily job after its last run shows `Awaiting first scheduled backup` until the next trigger. Airgap checks the previous membership, saved job time, run history and timer. A missed trigger, earlier attempt or lost recovery point still raises an alert. Removing a VM from the job leaves its existing points available without a daily objective.

The weekly image service receives the UTC attempt stamp in `AIRGAP_IMAGE_STAMP`. Use the same `YYYYMMDD-HHMMSS` folder name in the exporter. While that attempt runs, the console shows `Export in progress`. If it finishes after the last inventory, the image shows `Awaiting inventory` until the next listing. Only a matching complete export gets a link from the job to Restore. A failed transfer or an older overdue point still needs attention.

![Jobs with an offsite copy running and the nightly job’s schedule, membership and member results](images/jobs.png)

## Review coverage and reports

In Inventory, expand Protection objectives to review the latest matching point, point age, retained history and assigned jobs. Use Needs attention and Domain controllers to narrow the list. Open Active Directory forests to inspect discovery completeness, exact controller mappings, automatic job enrollment and any signed recovery review. Refresh stale discovery or provider checks before treating a row as current. [Workload protection](WORKLOAD-PROTECTION.md).

In Reports, use Explore reports, choose the report and period, then select Run report. Select a detail link to see the evidence for a job, workload, repository, forest or replica. Job performance separates failed, partial and skipped sessions and shows missed members and pending offsite copies. Replica evidence shows preparation and point age. Check live placement at the recovery provider. Use Download CSV or Print report to share reviewed results, or Recurring reports to schedule a private archive. [Reporting](REPORTS.md).

## Primary storage and archive copies

On Storage, test a local or mounted network target before choosing Save backups here. Mount NFS or SMB read-write on the backup server before selecting it. The switch copies and verifies the current repository before activation and preserves the existing copy. VM image exports and workstation backups use their own configured storage. Use [Repository capacity](REPOSITORY-CAPACITY.md) to manage working volumes and write reserves.

Provision cloud connections in `console.cloud_connections` before adding archive profiles. The built-in `b2` connection uses `B2_AIRGAP`. Add separate connections with distinct key families for other buckets or accounts.

```json
{
  "console": {
    "cloud_connections": {
      "offsite-b2": {"provider": "b2", "credential": "B2_OFFSITE"},
      "cold-azure": {
        "provider": "azure",
        "account": "examplearchive",
        "container": "airgap-archive",
        "credential": "AZURE_ARCHIVE_SAS"
      }
    }
  }
}
```

| Provider | Server credential and storage requirements |
|---|---|
| Backblaze B2 | `B2_OFFSITE_KEY_ID`, `B2_OFFSITE_APP_KEY`, `B2_OFFSITE_BUCKET`. Use an Object Lock bucket and a key scoped to the bucket and archive prefix. Allow reading the bucket's lock configuration, listing files, and reading and writing files and their retention. Exclude file deletion, governance bypass, and bucket retention changes. To see legal holds in `B2 archive`, the key the console reads a bucket with also needs `readFileLegalHolds`. |
| Azure Blob Archive | `AZURE_ARCHIVE_SAS` holds an HTTPS-only SAS scoped to the configured container. Use read, create, write, and list access without delete permission. Use an Archive-capable account and locked immutability. |

Choose `Add archive`, select the connection, and enter a profile name and a dedicated prefix, such as `airgap-archives/offsite/`. Keep the prefix separate from `airgap-store/` and other profiles on the same destination. Use `Test`, then set an independent archive schedule or use `Copy now`. A paused non-primary profile can be removed without deleting the cloud data.

To use B2 as primary, select `Save backups here` on its profile. Airgap keeps a full working repository on local or network storage and requires a verified B2 commit before it reports engine backup success. The B2 primary follows the engine schedule. Azure Blob Archive is an independent archive target.

Airgap can also set up a B2 bucket itself. It asks once for a Backblaze key that may create buckets and keys, makes or reuses a private bucket with Object Lock, creates two keys limited to that bucket and forgets the pasted key. If a setup is cut off, the next one in the same Backblaze account first removes what the earlier one left. A setup is finished when both the connection and the archive are saved. The same folder of a bucket cannot be connected twice. The backup key `airgap-backup-dst-<id>` is limited to one folder and has `listBuckets`, `readBucketEncryption`, `readBucketRetentions`, `listFiles`, `readFiles`, `writeFiles`, `readFileRetentions` and `writeFileRetentions`. The viewing key `airgap-view-dst-<id>` has `listBuckets`, `readBucketEncryption`, `readBucketRetentions`, `listFiles`, `readFileRetentions` and `readFileLegalHolds`. Neither can delete a file. On a server without a store it also creates one beside the server's own data, because B2 only holds copies. To do this, the pasted key needs `listBuckets`, `listKeys`, `writeKeys` and `deleteKeys`, and for a new bucket also `writeBuckets` and `deleteBuckets`. A pasted key that is already limited is kept as it is if it reaches only the chosen bucket and one folder in it and has no right beyond those of the backup key. Airgap names any extra right and refuses the key. Removing the destination deletes both keys at Backblaze and leaves the copies there.

A job can name B2 archive profiles as its destinations. Azure profiles only take copies of the whole store. After each run Airgap copies the job's new recovery points there, with the packs they need, as an archive set of its own. A point counts as copied once every pack it needs was read and checked, on the disk or share itself or here before the upload to B2. The backup is complete before its copy starts. In B2, every object a set needs, reused ones and the commit included, is locked until the same date, at least 30 days after the copy, and Airgap shows that date. A job shows a backup as copied to a place only if that backup is in a set there. A backup made before the place was chosen shows as `Backed up, not copied`. When a copy fails, the job shows `Backed up, copy failed` and Airgap tries again after five minutes, then at longer intervals up to six hours. A point that cannot be copied is named with the reason. It is tried again on its own and does not hold up the others. A point stays on this server until its copy is made, even when its retention has ended. Backups kept outside this server's store, such as workstation backups and VM image exports, are named in the result as not copied. Remove a destination from its jobs before removing the profile.

Storage displays the primary commit separately from the outcome of any follow-up work. Each archive keeps the last copy result visible alongside later checks. A check cannot convert a failed copy into a success.

![Storage with the active destination, network shares and independent archive profiles](images/storage.png)

### Review old backups in B2

Open `B2 archive` in the main navigation or choose `Browse B2 archive` in Storage. `Storage over time` shows each bucket’s latest size and measurement time beneath the chart. The dashed line tracks the local store after engine runs. Search the indexed buckets by system, bucket or run. Expand a row to see the newest backups first. `Open in Restore` selects a point without starting a restore. The archive browser uses the console's existing inventory and version listings and needs no delete permission.

1. Filter by `Missing from inventory` to find VM names absent from the latest successful VMware inventory. Check `Inventory uncertain` for duplicate names, case changes, templates and unavailable sources. Confirm the identity and any moves or renames in Inventory before deciding to retire a backup.
2. Open `Point filters` to narrow the list to backups made before midnight on the selected date, in the backup server’s time zone. Undated points are left out of a date search. Combine this with a system filter and choose individual points with incomplete images, active retention or a legal hold, unknown retention or hold status, or no match in the current store. Use `Clear filters` to return to all points. For the store comparison, a matching manifest name alone cannot verify the contents. Airgap pauses comparisons when their inputs are incomplete or stale.
3. Use `Pending images` for active transfers and exports awaiting inventory. `Incomplete images` lists interrupted or incomplete points separately. A complete listing confirms the descriptor and files are present. Use Verify to test a point. Review timestamps, completeness, retention and legal holds. Object Lock dates apply to the marker or manifest shown. Packs can be shared by many points. VM export sizes are measured before encryption. Neither these sizes nor a count of old versions indicates what a deletion would free.
4. Expand the storage breakdown for current objects, previous versions, hidden names, unfinished uploads, shared packs and other encrypted folders. Independent profiles can refer to other accounts or overlap these buckets. Use `View in Storage` to review and refresh their cached sets separately.
5. `Export review` saves the matching points across all pages, active filters, source timestamps and bucket context as JSON. Each system retains its overall totals and date range. Review is read-only. It never changes retention, deletes versions or treats a missing name as proof that a system was retired.

Expand Benchmark and lock-test data to inspect current uploads under `benchmarks/airgap/<source-id>/<16 lowercase hexadecimal characters>` and the exact `airgap-lock-test` prefix. Expand a repository fingerprint to see pack counts and bytes, metadata and recent recognized runs. A run with missing start, manifest or success evidence appears as partial. Pack totals belong to the repository. The page shows when the locks end and how many bytes come free by each date. Compare the listing time with those dates before drawing conclusions about retention. A failed scan keeps the last complete listing with its original timestamp.

Export review includes scratch evidence outside the filtered system rows. The scratch section is read-only. Its size figures describe the listed current uploads. Reclaimable capacity also depends on version history, shared packs, retention and legal holds.

For example, to review a decommissioned VM, select `Missing from inventory`, search for the old name and set the cutoff date. Save the review and compare it with the retirement record and any replacement system. Clear the date filter and check for newer or undated backups before you delete anything in [Clean up old backups](#clean-up-old-backups). Keep the last required recovery point and check the retention and legal hold status in the provider. If the listing is stale or a hold is unknown, leave the data in place.

![B2 archive with systems grouped by backup source and a review of individual points](images/b2-archive.png)

### Clean up old backups

For workstations, `Check again` matches each completion record to the exact versions of its repository descriptor, manifest and packs. It checks compliance retention through the actual completion lock, plus seven days for packs. These checks use the public recovery map. Run `airgap-engine tree-audit RUN` with the workstation service's protected configuration to authenticate the encrypted map before retiring a generation.

Leave the workstation writer idle during removal. The server checks the repository again before each batch and stops on a change. An unfinished run blocks cleanup even if it looks old. Check the writer and its saved checkpoint. A retry can finish removing the exact files approved before an interruption, provided a complete replacement still exists. A new version or a republished completion record requires another review.

Open `Clean up` in the menu. When you take a VM off the Inventory list, the message there says which backups it still has and leads to the same page. The page finds backups of systems no job covers any more, old copies in B2 that this server has already let go, workstation backups replaced by a newer full one, finished test repositories and data no backup uses. Folders that something else puts in B2 are listed as managed elsewhere and are never offered.

1. Choose `Check again` to read this server and B2 afresh. Nothing can be deleted from a list more than a day old, or while the inventory of a VMware server is out of date, since a missing system may only have been renamed. The page names a likely successor when it finds the same machine under another name. Systems are told apart by the ID vCenter gives them, not by name, so two VMs with one name have two entries with the end of their ID behind the name. A copy that has only a name counts for the one machine known by it. If it could be an older copy of a system in a job that has no newer backup yet, its newest one waits. Linux servers, volumes and the machines of Proxmox, Hyper-V and Docker are known by their connection and the ID of the machine. Such a system counts as backed up while a job has it, also a paused one, or while its own backup program, a backup service, a replica plan or the site file does. Remove one and connect it again, and the backups from before are listed as an earlier entry. The newest of them waits until the new entry has a backup. If a job names a system that Inventory no longer finds, the page names that job, and the newest backup it may have made stays.
2. Tick a system you no longer back up, a group or single backups. A system that is in a job, or may be, cannot be ticked as a whole. A backup that has to stay has no box and says why. The newest good backup of a system you still back up always stays, on this server and in B2. A VM export counts as good only when every file its description names is there. If Airgap cannot read the description of a newer export, that export stays as well. If a backup in B2 cannot be read, nothing in that store can be deleted until it can.
3. `Review and delete` shows what goes, what it frees now, what it frees later with every date, and what stays because other backups share it. Type the name to confirm. If second approval is on for retention, another administrator approves it first. The copies on this server then go, and the ones in B2 wait until you choose `Finish now` and paste the key.
4. Files under Object Lock wait under `Waiting to be removed` and go by themselves when their own lock ends. Before each deletion Airgap reads the file's lock, legal hold and use again. A longer lock, a hold or a backup that uses the file keeps it, and the page says so. It also asks again which systems your jobs cover, before each system and after every 100 files, so a system put back into a job keeps what is left. `Keep them after all` cancels what is still waiting.
5. After every run Airgap lists B2 again and records what was removed under `Earlier clean-ups`.

Nothing is deleted while this server's clock and B2's are more than five minutes apart, since locks and holds would then seem to end at the wrong time. Set the clock and choose `Check again`.

A system you no longer back up, or a group, can also have a standing rule that removes copies in B2 older than the days you set, once their lock ends. It is off until you turn it on. From then on it also deletes backups that are made or copied later, without showing you a list or asking first. It never touches the newest good backup, leaves copies on this server to the schedule and pauses while the system is in a job. `Automatic rules` lists every rule. Turning one off also keeps what it still had waiting. `Earlier clean-ups` names each backup a rule removed.

Airgap's own B2 keys should not be able to delete. While a clean-up runs the page asks for your Backblaze account's Master Application Key and waits three minutes. Airgap uses it to make a key named `airgap-cleanup-<number>-<run>` for each bucket the clean-up deletes in, limited to that bucket, with `listBuckets`, `listFiles`, `readFiles`, `deleteFiles`, `readFileRetentions` and `readFileLegalHolds`. The pasted key is not kept. The made keys are deleted at Backblaze at the end of the run.

If you choose to keep the key for the waiting files or turn on a rule, which needs a kept key to run by itself, the made key stays on this server. A key for one bucket cannot delete itself, so Backblaze gets an end date with it: 14 days after the last lock ends, or 999 days for a rule. Airgap forgets the key as soon as nothing waits for it. If a lock is made longer than the key lasts, or a rule outlives it, the page asks for your key again. A kept key means that someone who takes over the server can delete unlocked backups in that bucket. `Forget this key` removes it from the server.

You can paste a limited key of your own instead, made for one bucket with the same six capabilities. Airgap then uses that key and does not delete it at Backblaze. When the clean-up covers a second bucket, the page asks for the key to that one.

If the page says that legal holds cannot be read, the server's own key lacks `readFileLegalHolds`. Airgap treats an unknown hold as a hold. Give the server a key with `readFileLegalHolds` and `readFileRetentions` so that the lists show real dates.

![Clean up listing old backups by system, with what deleting them frees now and later](images/clean-up.png)

### Recover from an archive

On `Storage`, select the archive profile, choose `Refresh archive sets`, and pick a recovery point. The picker shows up to 100 recent sets. For an older one choose `Find set by ID` and enter the complete ID from the copy receipt. Use `Check status` to confirm availability. For an offline Azure set, choose `Request rehydration` and check its status until it becomes online. `Stage restore` downloads and verifies the entire selected set in a private directory on the backup disk. Keep an off-server copy of the repository key. The key is required to open the staged archive.

In `Staged archives`, choose `Open points`. Select a point and use `Browse files` to list its snapshot members, or `Verify point` to check it. Select a member and choose `Restore file`, then use `Download` when the result is ready. A member can be a whole disk. The backup disk must have room for the full restored member with 15 GB left in reserve. Download links expire two hours after completion. You can close the dialog and follow the request under `Archive activity`. The request and download remain there even if newer work has moved the request out of the short action log.

## Monitor and test

![Configuration showing encrypted settings transfer, repository setup, maintenance schedules, a worker update and approvals](images/configuration.png)

![Operations with backup and diagnostic tasks alongside their action history](images/operations.png)

Use Operations to find a recovery, maintenance or diagnostic task and inspect any unavailable reason. Open Action history to follow requests and read or download a log. Test alert delivery checks the configured mail route without changing alert state.

In Configuration, use Approvals to review pending requests and their receipts. Repository setup can inspect mounted storage or audit a registered archive before you prepare an isolated repository. Export downloads an encrypted settings archive. Recover verifies and prepares that archive for an administrator to install. [Repository setup](REPOSITORY-SETUP.md), [portable configuration](PORTABLE.md).

In Configuration > Software updates, check enrollment, the next maintenance window, the latest result and any reboot indication. Use Edit schedule or Check and install on an enrolled server. Maintenance waits for active work. The server can apply its local operating system policy and a signed Airgap release. A managed worker can update its enrolled Airgap components. Reboot remains an operator action. [Scheduled Airgap maintenance](UPDATES.md).

Monitoring clients can read `/api/status` with the configured status bearer. The `protection` block includes job counts and windows, the active working target, primary commit, independent copy results and coverage counts. Sign in to review evidence for individual workloads and failed or unobserved actions.
