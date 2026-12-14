# Automatic job membership

In Jobs, open a backup job or choose New backup job. Use Systems to pin individual workloads. Under Automatic membership, choose a vCenter source, a rule type and a target. Each include rule adds the VMs it matches. Exclusions take precedence over every include rule and pinned system.

| Target | What it matches |
|---|---|
| Cluster | VMs assigned to its compute resources, including powered-off VMs in its resource pools. |
| Folder | VMs in the selected VM folder, nested folders and vApps in that folder. |
| Tag | VMs that have the selected vCenter tag directly attached. The picker shows the tag category and name. |
| Virtual machine | Excludes one VM identity. Tag and folder rules can still match a replacement VM. |

Choose Preview membership. Review additions and removals against the latest job run, or against the saved job if it has no completed membership scan. The preview also shows explicit exclusions, unavailable systems and the full selection. Choose Review changes and Save job. If inventory changes the preview before save, reopen the editor and preview again. Removing a VM from job membership keeps its existing recovery points.

Rule targets come from a vCenter source imported through Inventory. If the target picker is empty, rescan the source and check that the vCenter account can read the VM folders, compute resources, tags and tag associations in scope. A secondary vCenter VM needs its own configured backup binding. Use Backup access in Inventory to test it.

Each run refreshes the sources referenced by the job before using its rules. Airgap binds rules to the vCenter instance and managed object identifiers, so renaming a folder, cluster or tag keeps its rule. The job accepts up to 32 rules and 128 selected systems. If a rule target disappears, inventory cannot be verified, or the match exceeds the limit, the run records the cause and holds dispatch. While the backup window remains open, Airgap can retry an uninitialized selection using the same rules. A valid selection of zero systems starts no backups and remains visible in Latest result.

After a run selects its systems, catch-up and Retry unsuccessful systems use that run's misses that still match the current job. Newly matched VMs join on the next run. A previous submission whose outcome is unknown remains held for confirmation.

See [vSphere folders](https://developer.broadcom.com/xapis/vsphere-web-services-api/latest/vim.Folder.html), [cluster compute resources](https://developer.broadcom.com/xapis/vsphere-web-services-api/latest/vim.ClusterComputeResource.html), and [vCenter tag associations](https://developer.broadcom.com/xapis/vsphere-automation-api/latest/api/cis/tagging/tag-association__action=list-attached-objects-on-tags/post/).
