# Install Airgap on Arch Linux

For a new x86-64 server, save the [Arch package](https://github.com/heidrickla/airgap-backup-and-recovery/releases/download/v0.2.0-17/airgap-backup-and-recovery-0.2.0-17-x86_64.pkg.tar.zst) and its [SHA-256 checksum](https://github.com/heidrickla/airgap-backup-and-recovery/releases/download/v0.2.0-17/airgap-backup-and-recovery-0.2.0-17-x86_64.pkg.tar.zst.sha256) in an empty directory. You can also [build the package](#build-the-package). For an upgrade, read the rollback steps below first. Run these commands in Bash from the download directory.

```bash
pkg=airgap-backup-and-recovery-0.2.0-17-x86_64.pkg.tar.zst
sha256sum --strict --check "$pkg.sha256" && sudo pacman -U "./$pkg" && pacman -Qkk airgap-backup-and-recovery
```

If the checksum fails, stop and get both files again from the same trusted build.

On the backup server, start the [setup wizard](SETUP.md#connect-the-console).

```sh
sudo airgap-console setup
```

Choose your browser address. For a new installation without a sign-in provider, choose option `1` for the certificate and option `1` for a local administrator. Review the changes. If a tool such as polkit is missing, setup offers to install it with pacman. Open the address the wizard prints, check the certificate fingerprint and sign in. Verify the installation at any time with `sudo airgap-console setup --check`.

If you already copied the sample settings and sign-in fails, [change the sign-in method](SETUP.md#finish-a-setup-started-with-an-older-package). Keep any existing backup keys and data.

The package installs `airgap-engine`, `airgap-console` and `airgap-directory` in `/usr/bin`, server units in `/usr/lib/systemd/system` and workstation templates in `/usr/share/airgap/workstation`. Review [service hardening](HARDENING.md) and enable only the backup schedules you configure. [Automatic maintenance](UPDATES.md) is optional.

For updates, pause timers and let active jobs finish. Keep a copy of the configuration and previous package. Install the new package with `pacman -U`, run `systemctl daemon-reload`, and restart the idle console. Confirm the health endpoint and schedules before resuming jobs. To roll back, install the previous package and restore any changed configuration.

To remove Airgap, disable the timers and stop its idle services, then run `sudo pacman -R airgap-backup-and-recovery`. Administrators keep their configuration, state, repositories and keys.

## Boot a recovery server on an isolated network

Give the recovery network a reachable time source before starting a cloud image. In the hardened Arch test VM, `pacman-init.service` waited for `time-sync.target` and SSH waited for package initialization. The console login prompt appeared while SSH and calendar timers were still waiting. From the VM console, check the dependency order on your image.

```bash
timedatectl show -p NTPSynchronized
systemctl list-jobs
systemctl show -p After sshd.service pacman-init.service
journalctl -b -u systemd-time-wait-sync.service
```

Use a trusted clock inside the cleanroom if it has no external route. Confirm time synchronization, console health and the next scheduled runs before relying on the server. The rehearsal verified that the updater deferred during a running job, installed when idle and restored the original disk byte for byte.

## Build the package

Build the [Debian package](SETUP.md#build-from-source) from the same revision first. Copy the resulting `.deb` and adjacent `.deb.sha256` to the Arch build host. Install `base-devel` and `git` there. From the matching checkout, set `deb` to the exact path of that package. The recipe verifies it, then reuses all three static binaries, units, guides and license notices.

```bash
bash packaging/arch/build.sh "${deb:?Set deb to your .deb path}" target/arch
```

The command runs `makepkg` as the invoking user and writes the pacman package and SHA-256 file to `target/arch`.
