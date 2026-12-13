# NTFS snapshot staging

Build with `cargo build --release --locked` on Windows. Hold an existing [VSS shadow copy](https://learn.microsoft.com/en-us/windows/desktop/vss/requestor-access-to-shadow-copied-data) throughout staging. Use its device object, a relative directory with forward slashes, and a fresh destination in a private, encrypted local staging parent. The stage contains plaintext file data and names.

```powershell
airgap-ntfs.exe '\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy12' 'Users/Example/Documents' 'D:\stage\one'
airgap-ntfs.exe '\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy15' 'Users/Example/Documents' 'D:\stage\two' 'D:\stage\one\manifest.json' $verifiedDigest
```

Get the prior manifest's lowercase SHA-256 from authenticated storage for the same source. Supply it only if all prior objects remain available. Omit both optional arguments to force a full read. A successful exit prints JSON with `mode`, `files_read`, `files_reused` and `manifest_sha256`. The caller must authenticate and retain the manifest and every referenced object before accepting this recovery point. Keep prior objects referenced by later manifests when expiring older points. Staging reads the shadow only. The caller owns snapshot creation, release, storage, verification and disposal of each private stage.

## Selection

The adapter inventories the entire subtree and reads the journal on the same shadow. It uses [journal bounds](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ns-winioctl-usn_journal_data_v0) and [USN records](https://learn.microsoft.com/en-us/windows/win32/fileio/change-journal-records). Multiple writes can share an open record. Reuse needs a prior close, a continuous journal with no later record for the file ID, one link, matching metadata and the same path. Files whose close has aged out before the baseline are reread until a close is observed. New paths and hard links are read in full. Deleted paths drop out of the inventory.

| Mode | Selection |
|---|---|
| incremental | Read streams for every entry lacking evidence of continuity. |
| full-baseline | Read all streams on first run, prior digest failure or source change. |
| full-discontinuity | Read all streams after a gap, rollback or journal identity change. |
| full-no-journal | Read all streams when the journal is unavailable, malformed or unsupported. |

If the run reports `full-no-journal`, check the caller's read access to the shadow volume. The stage is self-contained. Reparse points, EFS, invalid Windows names and incomplete reads stop the run. Select a supported subtree or use an image backup for those sources. Discard failed stages and retry in a new directory.

## Recovery

Verify the selected manifest against its authenticated digest and require format `airgap-ntfs-v1`. Use its complete `entries` map to populate a new, empty NTFS directory. The empty path is the root. Validate each relative component and named stream with `validate_name` and refuse collisions, absolute paths, reparse points and traversal. Create directories first. For each stream, locate `objects/<sha256>` in retained storage, check its length against `metadata.lengths` and verify SHA-256 before publication. The empty name means ordinary file contents. Write other streams as `path:stream`, including directory streams. For repeated file IDs, check the stream maps agree and create hard links to the first restored file. Apply creation and last-write times as Windows FILETIME ticks and restore applicable attributes after writing children. Publish only after every entry checks out.

This is file-content recovery. It omits ACLs, ownership, extended attributes and physical allocation layout. The inventory, prior manifest and journal change map reside in memory. `cargo test --locked` exercises the staging and recovery contract with synthetic journal pages and local files. The fixture represents named streams as separate files on Linux.
