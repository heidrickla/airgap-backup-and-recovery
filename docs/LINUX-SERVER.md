# Linux servers

Airgap backs up a Linux server over SSH. You give it the server's address and a login once. It needs no agent on the server and no share.

## What a server needs

A server needs a running SSH service, an administrator's login (root, or a user that may use `sudo`) and the tools every ordinary Linux system has. Current Debian, Ubuntu, Arch, Red Hat, Alma, Rocky and Fedora systems qualify as they are installed. Airgap reads files with GNU tar. A small Red Hat, Alma or Rocky system has no tar, and there Airgap uses the Python that the system itself depends on. Alpine, OpenWrt and other BusyBox systems have only a short version of tar. Airgap installs the full one there with the system's own package manager (`apk` or `opkg`) when you add the server, and takes it off again when you remove it. A tar that was there before stays. If the package manager fails, for example because the server cannot reach its package source, Airgap repeats what it said and leaves nothing behind.

## What Airgap puts on a server

The login is used once and then forgotten. It leaves:

- a user `airgap-backup`, without a password, that owns nothing
- a key for that user that can start one program and nothing else, from `/home/airgap-backup/.ssh/authorized_keys`
- one line in `/etc/sudoers.d/airgap-backup` that lets the user run that program as root, without any options
- the program, `/usr/local/lib/airgap/source.sh`, and beside it the file `approved`
- on Alpine, OpenWrt and similar systems, the package `tar`, noted in the file `installed` beside the program

`source.sh` is a gate of about fifty lines. For each backup Airgap sends the program that reads the files, the gate checks its SHA-256 against `approved`, runs it from a private folder under `/run`, and the folder is removed when the run ends. Nothing keeps running between backups. A server without `sudo` gets the same limited key on root's own account instead of the extra user.

Removing the server in Airgap takes all of this off again. It needs the login once more, because the limited key cannot change the server. Airgap asks for the user name first, then for the password or key that the server wants from that user. If a check or a backup is still reading the server, Airgap waits about 20 seconds for it, then says so and leaves the user until you try again. It never stops a backup. Backups stay. If the server is gone or does not answer, Airgap destroys its key and removes the entry, and tells you that the user is still on the server.

## What is in a backup

Every file on the server's own disks, with owners, permissions, access lists, extended attributes, links and sparse files. These are left out, and the backup lists each one:

- network folders, which belong to another machine
- removable disks and file systems that Linux only borrows, such as NTFS
- the storage of containers under `/var/lib/docker` and similar folders when it is a separate file system
- swap files in use, and folders that exist only while the server runs, such as `/proc`

Where a disk uses Btrfs, ZFS or LVM with free space, Airgap reads a snapshot and removes it afterwards, also after a lost connection. The point is then marked Crash-consistent: like the disk of a server that lost power. Any other disk is read while the server runs, and the point is marked Read while running. Files that changed or disappeared during the read are counted and the first twenty are named. A file that cannot be read fails the backup.

Databases need more than their files. The point names the databases that were running. Also make a dump with the database's own tool, on a schedule before the backup, so that the dump is part of it.

## Get files back

1. Open Restore, choose Single files, then the server and the point.
2. Select Browse files and open the folders.
3. Select Download beside a file.

To get everything back, open the point in Inventory and select Restore all files. Enter a new or empty folder on the backup server, for example `/srv/restore`. A folder inside the store of backups is refused, on any of its disks, because restored files are not encrypted. The files appear under `files` in that folder. `disks.txt` beside it records how the server's disks were divided. Only root can open the folder, because it holds the server's private files: a folder that belonged to someone else becomes root's own. A file name that a mounted disk was covering is kept under a name ending in `.under-mount`.

## Rebuild a whole server

Use this when the machine or its system disk is gone. You need a replacement machine or VM, a live Linux image to start it from (Debian, Ubuntu or SystemRescue) and SSH access from the backup server to it.

1. Find the point. On the backup server run `airgap-engine native-tree <point> /srv/restore`, or use Restore all files, and read `/srv/restore/disks.txt`. The point's name is in the Restore view.
2. Start the replacement from the live image, in the same way the old server started. `disks.txt` says uefi or bios.
3. Make partitions like the ones listed, no smaller than what was used. Give each file system the UUID it had, so `/etc/fstab` still fits: `mkfs.ext4 -U <uuid>`, `mkfs.xfs -m uuid=<uuid>`, `mkfs.btrfs -U <uuid>`, `mkfs.vfat -i <uuid without the dash>`, `mkswap -U <uuid>`.
4. Mount them under `/mnt` as they were mounted before: `/` first, then `/boot`, `/boot/efi` and the rest.
5. On the backup server, send each file system in turn, `/` first:

   ```sh
   airgap-engine native-tar <point> / | ssh root@<replacement> 'tar --extract --numeric-owner --same-permissions --acls --xattrs --xattrs-include="*" --delay-directory-restore --directory=/mnt'
   airgap-engine native-tar <point> /boot | ssh root@<replacement> 'tar --extract --numeric-owner --same-permissions --acls --xattrs --xattrs-include="*" --delay-directory-restore --directory=/mnt/boot'
   ```

   A vfat file system such as `/boot/efi` cannot hold owners. Add `--no-same-owner --no-acls --no-xattrs` for it.
6. On the replacement, mount the live system's folders and enter the restored one:

   ```sh
   for dir in dev proc sys run; do mount --rbind /$dir /mnt/$dir; done
   chroot /mnt
   ```

7. Install the boot loader. On Debian, Ubuntu and Arch with BIOS: `grub-install /dev/<disk>`. With UEFI: `grub-install --target=x86_64-efi --efi-directory=/boot/efi` (`/boot` on some Arch systems). On Red Hat, Alma, Rocky and Fedora: `grub2-install /dev/<disk>` with BIOS, or `dnf reinstall shim-x64 grub2-efi-x64` with UEFI.
8. Rebuild the start-up files for the new hardware: `update-initramfs -u -k all && update-grub` on Debian and Ubuntu, `mkinitcpio -P && grub-mkconfig -o /boot/grub/grub.cfg` on Arch, `dracut -f --regenerate-all && grub2-mkconfig -o /boot/grub2/grub.cfg` on Red Hat systems.
9. On a system with SELinux, run `touch /.autorelabel`.
10. Leave the chroot, start the replacement without the old server on the network, and check its address, its services and its data. Then let it take the old one's place.

Practise this once on a spare VM before you need it.

## When something goes wrong

| Message | What to do |
|---|---|
| The server did not accept that user name and password | Check both. Many servers do not let root sign in with a password. Use your own user. |
| The server lets people in only with a key | Paste a private key that can sign in and has no passphrase. Airgap uses it once, like a password. |
| This server's identity has changed | If you reinstalled the server, remove it and add it again. If not, find out what answers at its address before you go on. |
| Another machine answers at this server's address | The address now belongs to a different machine. Check it, then add the right one. |
| This server has not approved the program Airgap reads it with | Connect the server again with its login. |
| The server's package manager could not install the full version of tar | Read what it said at the end of the message. Most often the server cannot reach its package source. Then try again. |
| A snapshot from an earlier backup is still on this server | The next backup tries to remove it. If the message returns, restart the server. |
| The disk that holds the backups is full | Free space on it, or choose a larger one. |

## Computers that are often off

Airgap reads a server when the backup is due, so the server has to be on. A laptop or workstation that is often off can get a program of its own that starts backups itself and catches up after it was off. An ordinary server never gets it.

1. Add the computer like any Linux server.
2. Open it in the list of connected systems and tick This computer is often off or away.
3. Choose a Backblaze B2 destination for its backups and press Install. If the computer already has backups made another way, open Change how first and choose Files, sent by Airgap's backup program. Enter the administrator's login again, and a Backblaze key that may create keys, such as the account's Master Application Key. Both are used once.

Airgap makes a Backblaze key that can only add to this computer's own folder in the bucket, `airgap-computers/<id>/`. It copies the program over the login, checks it on arrival, starts its schedule and waits for its first report. If any of this fails, the program and the new key are removed again.

The program reads ZFS file systems only, and the message at the end names the others. It keeps 14 days of backups. Airgap can still back up the whole computer over its login whenever it is on.

The key that opens these backups is on the computer and in `/etc/airgap/computers/<id>.json` on the backup server. Include that file in the backup of the backup server: without either copy, nobody can read the backups. Removing the program or the computer keeps the file.

Removal counts as done only when the program is stopped and its files and keys are off the computer. If something is left, Airgap says what, the program stays in the list, and you can press Remove again. The last message names the computer's key at Backblaze, `airgap-backup-<id>` with its keyID. Delete it there under Application Keys: Airgap keeps no copy of it and may not delete it for you.
