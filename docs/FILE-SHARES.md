# Protect and recover SMB and NFS shares

Use one Export workload for each read-only SMB or NFS mount. Airgap archives the file tree as seen by the Linux backup server and seals the archive in its repository. Install GNU tar and coreutils on that server.

## Enroll and back up a share

Mount the share at a dedicated path using a read-only account and the mount's `ro` option. Keep SMB credentials in the operating system's protected mount configuration. A mounted share must be readable by the backup process, including directories that require traverse permission. On NFS, check the effective access of the backup account when the server applies root squashing.

Check filenames from the backup server before enrolling a share. Include a name with accented or non-Latin characters. If the SMB client displays it incorrectly, check [the client's character set](https://man7.org/linux/man-pages/man8/mount.cifs.8.html) and its kernel support for UTF-8. In our SMB 3.1.1 rehearsal, loading the client's missing `nls_utf8` module and mounting with `iocharset=utf8` preserved the original spelling. Compare the name again after extraction. A checksum alone cannot detect a renamed file.

For a share with several server-side filesystems or SMB DFS referrals, identify each data-bearing tree. Mount, enroll, and schedule each tree separately at sibling mountpoints. Keep the spool, recovery area, and repository outside the share. If a mounted tree gains a nested mount, Airgap rejects the capture.

Under [site connections](INVENTORY.md#site-connections), register an Export connection. Use the [export setup](EXPORTS.md) for its spool, recovery directory, and age policy. Set its provider to `smb` (Linux CIFS/SMB3) or `nfs`. This SMB workload uses a mount and source name that contain spaces.

```json
{
  "id": "engineering",
  "identity": "filer-2-engineering",
  "name": "Engineering files",
  "format": "posix-tar",
  "mount": {
    "directory": "/mnt/Engineering Files",
    "remote": "//filer.example.test/Engineering Files"
  }
}
```

For NFS, a source can be `filer.example.test:/exports/Engineering Files`. Use the source name reported by the Linux mount table in the backup process's mount namespace. Use ordinary spaces in JSON values where the mount table shows `\040`. An alias for the same host or share can have a different source name. Use the same workload identity while it protects the same dataset and change it when the dataset is replaced.

Import the connection in Inventory, select the share, and run Backup access. Then use Backup now or assign the workload to a job. Confirm that Recovery points shows a committed point for that workload. Airgap checks the source, read-only state, and absence of nested mounts before and after the read. It holds the original mount open while archiving and fails if tar reports unreadable or skipped entries. Keep the mount layout stable during backup. Verify the covered roots when changing a server export or its referrals.

## Capture a fixed point in time

A read-only client mount can still see changes made on the server. For a consistent tree, read an immutable server snapshot. A mounted capture records when Airgap started reading. Track the server's snapshot creation time when assessing recovery age.

To retain the original timestamp in Airgap, prepare a complete POSIX tar archive from the snapshot and enroll a file-import workload with format `posix-tar` and no `mount` entry. Use [register-export](EXPORTS.md) with the snapshot's original capture time including its time zone. Set the export age policy to your recovery objective. Import the file-import workload into its backup job and confirm its point shows the original capture time.

## Rehearse recovery

In Recovery points, open the exact point in Restore. Confirm the workload and timestamp, then stage the archive under a fresh destination name in the configured private recovery directory. Join that directory with the filename Restore reports to get the archive path below. List its contents first. Extract into a newly created private directory on an isolated recovery system as a user with access to the staged archive.

```sh
archive=/path/to/staged-archive
tar --list --verbose --file "$archive"
umask 077
mkdir /srv/recovery/engineering-rehearsal
mkdir /srv/recovery/engineering-rehearsal/tree
tar --extract --file "$archive" --directory /srv/recovery/engineering-rehearsal/tree \
  --no-same-owner --no-same-permissions --acls --xattrs
```

Compare required directories, sample file hashes and sizes, and links with the source snapshot or a manifest from it. Test sparse files, ownership, ACLs, and extended attributes that matter to users on a recovery filesystem that supports them. The rehearsal command keeps ownership with the extracting user and applies the restrictive umask. Where the target uses the same UID and GID assignments, an administrator can rehearse the intended ownership and permissions with `--numeric-owner --same-owner --same-permissions` in the isolated environment.

Airgap archives the POSIX metadata the Linux client exposes. SMB ownership and mode can be client mappings. Windows security descriptors, inheritance, alternate data streams, and server share permissions require a server-native backup and recovery procedure when they are part of the recovery requirement. Recreate the target share settings and test access as representative users before returning files to service.

## Repeat the mount test

Use an isolated Linux guest and synthetic files only. Export a small tree with a Unicode name and a binary file over both protocols. Keep its archive under 32 MiB. Mount `127.0.0.1:/srv/share-test-data` at `/mnt/NFS Files` and `//127.0.0.1/Engineering Files` at `/mnt/SMB Files`, both read-only. Precompute the SHA-256 sums from the original tree using relative paths.

Under a private local directory outside those mounts, run the following from the repository root with permission to read both shares. Substitute the path to the private directory.

```sh
umask 077
AIRGAP_SHARE_TEST_ROOT=$(mktemp -d /path/to/private/exercise.XXXXXXXX)
export AIRGAP_SHARE_TEST_ROOT
mkdir "$AIRGAP_SHARE_TEST_ROOT/incoming" "$AIRGAP_SHARE_TEST_ROOT/recovered"
cargo test --locked --manifest-path console/Cargo.toml --bin airgap-console \
  mounted_shares_capture_and_recover -- --ignored
```

The test exercises discovery, preflight, capture, staging, overwrite refusal and a mismatched remote. Extract `recovered/nfs.tar` and `recovered/smb.tar` from the test directory into separate empty directories. Run `sha256sum --check` against the original list from each extracted tree. Both files passed on NFS 4.2 and SMB 3.1.1 in the loopback rehearsal. Repeat the permission checks on your own filer.
