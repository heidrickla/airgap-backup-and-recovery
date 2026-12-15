# Install Airgap on Arch Linux

Download the x86_64 `.pkg.tar.zst` and its matching `.sha256` from the same release. Verify the download and install it with pacman.

```bash
pkg=airgap-backup-and-recovery-0.2.0-1-x86_64.pkg.tar.zst
sha256sum --check "$pkg.sha256" && sudo pacman -U "./$pkg"
pacman -Qkk airgap-backup-and-recovery
```

Use the filenames from the release you install. If the checksum fails, download both files again from the same release before installing.

The package installs `/usr/bin/airgap-engine`, `/usr/bin/airgap-console`, server units in `/usr/lib/systemd/system`, and workstation templates in `/usr/share/airgap/workstation`. Install `polkit` for a console server. Follow the [server setup](SETUP.md#connect-the-console), then enable the schedules you configure.

For updates, pause timers and let active jobs finish. Keep a copy of the configuration and previous package. Install the new package with `pacman -U`, run `systemctl daemon-reload`, and restart the idle console. Confirm the health endpoint and schedules before resuming jobs. To roll back, install the previous package and restore any changed configuration.

To remove Airgap, disable the timers and stop its idle services, then run `sudo pacman -R airgap-backup-and-recovery`. Administrators keep their configuration, state, repositories and keys.

## Build the package

Use the matching project Debian package and SHA-256 file as build inputs. The Arch recipe reuses the two static binaries and their third-party license notices. Use the repository checkout for the same release, and install `base-devel` and `git` on the Arch build host.

```bash
bash packaging/arch/build.sh /path/to/airgap-backup-and-recovery_0.2.0-1_amd64.deb target/arch
```

The command runs `makepkg` as the invoking user and writes the pacman package and SHA-256 file to `target/arch`.
