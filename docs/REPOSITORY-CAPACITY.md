# Working repository capacity

The working repository keeps one verified set of recovery points. Extra volumes hold new packs under `.airgap-capacity` on the mount. The engine chooses the volume with the most free space after its reserve each time it starts a new pack. Existing packs stay where they were written until consolidation. Every enrolled volume must stay mounted for reads, including volumes with writes paused.

## Add capacity

Airgap reserves `/srv/airgap-scratch` for temporary files and writes from instantly recovered VMs. Storage shows the disk separately under Capacity volumes. Airgap excludes this mount, mounts beneath it and other paths to the same filesystem from new repository choices. A UUID in `/etc/fstab` identifies the disk even if the recovery mount is offline. Any volume already enrolled stays in its repository and still counts toward capacity if writable. Leave the disk permissions intact. Use another filesystem to add backup capacity.

1. Mount a supported local filesystem or network target on the backup server. Prepare or register the target with the server's repository setup procedure. Storage lists candidates that the engine can use as writable devices separate from the volumes already enrolled.
2. Open Storage, then Working repository capacity and Capacity volumes. Choose Add capacity for the candidate. Set a reserve in whole GiB. The default is 15 GiB and the permitted range is 15 to 65,536 GiB. Leave room for at least one configured pack after the reserve. The working primary keeps its existing 15 GB reserve.
3. Review the effect and type the displayed volume label. If the repository category requires a second approver, another authorized operator approves the request from Configuration. Reopen a review if the working topology has changed since you opened it.

The capacity panel shows free space, reserve, usable space and the state of each volume. The forecast uses newly stored bytes reported by successful engine backup runs across at least three observed days in the past 14 complete UTC days. It estimates how many backup days the current usable space could cover at that recorded rate. Reclaimed space and future changes in backup size are outside the estimate. Missing readings or insufficient history show Unknown.

## Pause, resume, or consolidate

- Pause writes stops new packs from going to that volume. Keep the volume online so existing points that use its packs remain readable. Resume writes makes the volume eligible again with its existing reserve.
- Consolidate to working primary copies all data into a fresh, verified single-volume generation on the current local or mounted working primary. Keep every enrolled volume online and leave room for the fresh generation. Airgap switches only after verification and retains the source copies.
- Choosing a different mounted working primary also consolidates and verifies the working copy before switching. A Backblaze B2 primary can still use a pooled working copy. The capacity controls apply to that working copy, and the cloud primary keeps its existing verification and archive behavior.
- Staged restores and prepared downloads do not move with the store. After a move the Console looks for them beside the new store, so copies you prepared before no longer show. Finish with them first, or prepare them again. The old ones stay in the `restore` and `airgap-downloads` folders of the old place until you delete them there.

A move or consolidation preserves each recovery point’s capture time and copies its roll-up hold with the original deadline. Airgap verifies the hold against the manifest before the switch. A damaged hold stops the move. If a hold changes between attempts, even when the file size stays the same, Airgap starts a new copy and leaves the previous attempt intact.

If consolidation stops during the copy, rerun the same operation with the same mounted volumes and source contents. Airgap recognizes an unfinished generation, checks each existing file against the source and budgets space for the remaining files. If a device, directory or source inventory has changed, the previous attempt may no longer match. Airgap leaves unrecognized copies in place.

The primary still needs room for metadata even when extra volumes accept packs. A low primary can produce a warning while the pool remains writable. An unavailable member or a pool without room for a complete pack needs attention before the next backup. The engine budgets the encrypted index and footer against free space when sealing a pack. Concurrent writers and filesystem allocation overhead can still affect available space.

If any enrolled volume is unavailable, restore its mount before changing the pool. The request carries both the storage settings revision and the working capacity revision, and the engine checks space and volume availability at execution.
