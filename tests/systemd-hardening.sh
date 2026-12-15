#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C

repo=$(cd -- "$(dirname -- "$0")/.." && pwd)
units=${1:-$repo/etc/systemd/system}
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT

require() {
    if ! grep -Fxq -- "$2" "$1"; then
        printf '%s is missing %s\n' "$1" "$2" >&2
        exit 1
    fi
}

for job in backup offsite; do
    name=airgap-engine-$job.service
    source=$units/$name
    require "$source" 'Type=oneshot'
    require "$source" 'NoNewPrivileges=yes'
    require "$source" 'RestrictRealtime=yes'
    require "$source" 'LockPersonality=yes'
    require "$source" 'SystemCallErrorNumber=EPERM'

    # Syntax verification also runs before the package binaries are installed.
    sed -E 's@^(Exec(Start|StopPost)=)-?/usr/bin/airgap-engine .*@\1/usr/bin/true@' \
        "$source" > "$scratch/$name"
done

backup=$units/airgap-engine-backup.service
require "$backup" 'ExecStart=/usr/bin/airgap-engine backup'
require "$backup" 'ExecStopPost=-/usr/bin/airgap-engine reconcile --no-wait --sweep'
require "$backup" 'TimeoutStartSec=3h30min'
require "$backup" 'TimeoutStopSec=30min'
require "$backup" 'CapabilityBoundingSet=~CAP_SYS_BOOT CAP_SYS_PTRACE CAP_SYS_TIME CAP_WAKE_ALARM'
require "$backup" 'SystemCallFilter=~@debug @reboot @swap setdomainname sethostname'

offsite=$units/airgap-engine-offsite.service
require "$offsite" 'ExecStart=/usr/bin/airgap-engine offsite --creds B2_AIRGAP --jobs 8'
require "$offsite" 'TimeoutStartSec=4h30min'
require "$offsite" 'CapabilityBoundingSet=~CAP_SYS_ADMIN CAP_SYS_BOOT CAP_SYS_PTRACE CAP_SYS_TIME CAP_WAKE_ALARM'
require "$offsite" 'SystemCallFilter=~@debug @mount @reboot @swap'
for protection in ProtectHostname=yes 'ProtectSystem=full' ProtectKernelTunables=yes ProtectKernelModules=yes \
    ProtectKernelLogs=yes ProtectControlGroups=yes PrivateDevices=yes; do
    require "$offsite" "$protection"
done

systemd-analyze verify --man=no --generators=no --recursive-errors=yes \
    "$scratch/airgap-engine-backup.service" "$scratch/airgap-engine-offsite.service"
printf '%s\n' 'Backup and offsite service policy verified.'
