# Scheduled backup service hardening

`airgap-engine-backup.service` and `airgap-engine-offsite.service` run as root. Both restrict privilege gains on exec, hostname changes, realtime scheduling, changes to process personality, tracing, reboot and swap operations. Both keep the existing repository locks, credential reads, outbound connections and ability to start child processes. Systemd applies the service settings to `ExecStartPost=` and `ExecStopPost=` as well. [systemd.exec(5)](https://www.freedesktop.org/software/systemd/man/255/systemd.exec.html)

| Service | Access retained |
| --- | --- |
| Backup | The host mount namespace and device access for storage helpers. The Console's Bash launcher and its optional site hooks share the same settings as the packaged launcher. The stop hook can reconcile journaled work and clean up VMware resources with `govc`. |
| Offsite | Writable repository and state paths for the same startup reconciliation used by backup. The offsite job can read site credentials and pre-mounted repositories, and invoke `curl` and `govc`. Its system and kernel paths are protected, and it uses a private `/dev` with basic devices. |

## Site configuration

Mount NFS or SMB repository storage on the host before starting the job. Existing mounts are visible to both services. Backup filters the hostname and domain name syscalls directly so its helpers can create host-visible mounts. For an offsite hook that needs to prepare a mount, have systemd manage the mount separately and add `RequiresMountsFor=/absolute/repository/path` under `[Unit]` in a service drop-in. This orders the copy after the mount.

The offsite job can still write to storage under `/srv`, `/mnt`, `/home` and `/var`, including the default Airgap and custom state paths. If the existing layout puts writable offsite data under a path protected by `ProtectSystem=full`, add the exact directory to a service drop-in. Create the directory before starting the job.

```ini
[Service]
ReadWritePaths=/etc/airgap-local/offsite-state
```

`ReadWritePaths=` grants access inside the service's mount namespace. Underlying mount options and file ownership still apply. Config files, CA bundles, SSH material and credential files remain readable to the service when their permissions allow it. Keep writable data and credentials in separate directories so the exception applies only to the data. [systemd.exec(5)](https://www.freedesktop.org/software/systemd/man/255/systemd.exec.html#Sandboxing)

Keep local `ExecStart=` replacements and notification hooks in drop-ins under `/etc/systemd/system/SERVICE.d/`. Check the effective commands and settings with `systemctl cat SERVICE` before reloading. If a site helper fails with `Operation not permitted`, check the failed operation against the service's `SystemCallFilter=` and `CapabilityBoundingSet=`. If it requires a host administration operation, have the host perform it as a separate dependency. Recheck backup reconciliation and success and failure notifications after changing a launcher or hook.

For ordinary process priority use `nice` or the unit's `Nice=` setting. On newer systemd releases, `RestrictRealtime=` also blocks `sched_setattr()`, which recent `chrt` versions use for ordinary scheduling policies. [systemd realtime filter](https://github.com/systemd/systemd/blob/v262/src/shared/seccomp-util.c) [util-linux chrt](https://github.com/util-linux/util-linux/blob/master/schedutils/chrt.c)

## Verification in a disposable VM

Run the parser and static checks with `bash tests/systemd-hardening.sh`. On Ubuntu or Arch with a system systemd manager, use the runtime fixture as root. It requires Bash, curl, hostname, strace and util-linux. TCP port 49198 on the guest's loopback interface must be free.

```sh
bash tests/systemd-hardening-vm.sh --vm
bash tests/systemd-hardening-vm.sh --vm /mnt/test-repository
```

The second form exercises a dedicated test mount prepared on the VM, such as an ext4, SMB or NFS test volume. The fixture creates temporary services, a local HTTP listener, synthetic credentials and temporary state. It checks that a plain root service can trace its child and write to its test configuration directory, that hardening blocks tracing in both jobs and configuration writes in offsite, and that the backup launch and cleanup hooks can share a host-visible bind mount. It also checks that success can send a notification and a failed backup still runs its cleanup hook. Run a separate backup and offsite job against disposable VMware and object storage targets to verify engine receipts, actual vSphere and storage behavior, and the site's own hooks.
