#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C

require_denial() {
    local expected=$1 output
    shift
    if output=$("$@" 2>&1) || [[ $output != *"$expected"* ]]; then
        printf 'Expected %s from %s, got %s\n' "$expected" "$*" "$output" >&2
        exit 1
    fi
}

case ${1:-} in
    --start)
        work=$2
        mode=$3
        test "$AIRGAP_FIXTURE_CREDENTIAL" = throwaway-fixture
        test "$(<"$work/input")" = source
        mkdir -- "$AIRGAP_FIXTURE_STORE/$mode"
        mv -- "$AIRGAP_FIXTURE_STORE/$mode" "$AIRGAP_FIXTURE_STORE/$mode.saved"
        caps=$(awk '/^CapBnd:/ {print $2}' /proc/self/status)
        # Linux capability numbers for SYS_ADMIN, SYS_PTRACE, SYS_BOOT, SYS_TIME and WAKE_ALARM.
        admin=$((1 << 21))
        excluded=$(((1 << 19) | (1 << 22) | (1 << 25) | (1 << 35)))

        if [[ $mode == control ]]; then
            grep -Eq '^NoNewPrivs:[[:space:]]+0$' /proc/self/status
            (( (16#$caps & excluded) == excluded ))
            strace -qq -e trace=none /usr/bin/true
            hostname "$(hostname)"
            touch -- "$AIRGAP_FIXTURE_CONFIG/control"
        else
            grep -Eq '^NoNewPrivs:[[:space:]]+1$' /proc/self/status
            (( (16#$caps & excluded) == 0 ))
            require_denial 'Operation not permitted' strace -qq -e trace=none /usr/bin/true
            nice -n 1 /usr/bin/true
            if hostname "$(hostname)"; then
                printf '%s\n' 'Expected hostname changes to be denied' >&2
                exit 1
            fi
        fi

        if [[ $mode == offsite ]]; then
            (( (16#$caps & admin) == 0 ))
            require_denial 'Read-only file system' touch -- "$AIRGAP_FIXTURE_CONFIG/offsite"
            require_denial 'permission denied' mount --bind "$work/source" "$work/mount"
        else
            (( (16#$caps & admin) == admin ))
            mount --bind "$work/source" "$work/mount"
            touch -- "$work/$mode-mounted"
        fi
        if [[ $mode == failed ]]; then
            printf '%s\n' start-exit-41 > "$work/failed-start"
            exit 41
        fi
        exit 0
        ;;
    --success)
        work=$2
        mode=$3
        if [[ $mode != offsite ]]; then
            mountpoint --quiet "$work/mount"
        fi
        body=$(curl --silent --show-error --fail --max-time 5 "http://127.0.0.1:49198/$mode")
        test "$body" = heartbeat
        printf '%s\n' "$body" > "$work/$mode-success"
        exit 0
        ;;
    --stop)
        work=$2
        mode=$3
        if [[ -e $work/$mode-mounted ]]; then
            mountpoint --quiet "$work/mount"
            umount -- "$work/mount"
        fi
        printf '%s\n' "$SERVICE_RESULT" > "$work/$mode-stop"
        exit 0
        ;;
    --http)
        read -r method request protocol
        test "$method" = GET
        while IFS= read -r line && [[ $line != $'\r' ]]; do :; done
        # The listener is a separate service in the host mount namespace.
        case $request in
            /control|/backup) mountpoint --quiet "$2/mount" ;;
            /offsite) if mountpoint --quiet "$2/mount"; then exit 1; fi ;;
            *) exit 1 ;;
        esac
        printf 'HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nheartbeat'
        exit 0
        ;;
    --vm)
        ;;
    *)
        printf 'Usage in a disposable systemd VM as root: bash %s --vm [mounted-storage-directory]\n' "$0" >&2
        exit 2
        ;;
esac

test "$EUID" -eq 0
repo=$(cd -- "$(dirname -- "$0")/.." && pwd)
bash "$repo/tests/systemd-hardening.sh"
work=$(mktemp -d /run/airgap-hardening.XXXXXXXX)
tag=${work##*/}
unit_dir=/run/systemd/system
job_units=("$tag-control.service" "$tag-backup.service" "$tag-offsite.service" "$tag-failed.service")
socket=$tag.socket
listener=$tag@.service
config=
storage=

cleanup() {
    systemctl stop "${job_units[@]}" "$socket" >/dev/null 2>&1 || true
    systemctl reset-failed "${job_units[@]}" "$socket" >/dev/null 2>&1 || true
    if mountpoint --quiet "$work/mount"; then umount -- "$work/mount"; fi
    for unit in "${job_units[@]}" "$socket" "$listener"; do
        rm -f -- "$unit_dir/$unit"
    done
    systemctl daemon-reload
    if [[ -n $storage ]]; then rm -rf -- "$storage"; fi
    if [[ -n $config ]]; then rm -rf -- "$config"; fi
    rm -rf -- "$work"
}
trap cleanup EXIT

config=$(mktemp -d "/etc/$tag.XXXXXXXX")
storage=$(mktemp -d "${2:-/srv}/$tag.XXXXXXXX")
cp -- "$0" "$work/probe.sh"
mkdir -- "$work/source" "$work/mount"
printf '%s\n' source > "$work/input"
printf 'AIRGAP_FIXTURE_CREDENTIAL=throwaway-fixture\nAIRGAP_FIXTURE_CONFIG=%q\nAIRGAP_FIXTURE_STORE=%q\n' \
    "$config" "$storage" > "$config/creds.env"

cat > "$unit_dir/$socket" <<'EOF'
[Socket]
ListenStream=127.0.0.1:49198
Accept=yes
EOF
cat > "$unit_dir/$listener" <<EOF
[Service]
ExecStart=/bin/bash $work/probe.sh --http $work
StandardInput=socket
StandardOutput=socket
EOF

for mode in control backup offsite failed; do
    unit=$unit_dir/$tag-$mode.service
    cat > "$unit" <<EOF
[Service]
Type=oneshot
TimeoutStartSec=30s
TimeoutStopSec=30s
ExecStart=/bin/bash -c 'set -ae; . $config/creds.env; set +a; exec /bin/bash $work/probe.sh --start $work $mode'
ExecStartPost=/bin/bash $work/probe.sh --success $work $mode
EOF
    if [[ $mode != offsite ]]; then
        printf 'ExecStopPost=/bin/bash %s/probe.sh --stop %s %s\n' "$work" "$work" "$mode" >> "$unit"
    fi
    if [[ $mode != control ]]; then
        job=backup
        if [[ $mode == offsite ]]; then job=offsite; fi
        sed -En '/^(NoNewPrivileges|Protect[^=]+|Restrict[^=]+|LockPersonality|Private[^=]+|CapabilityBoundingSet|SystemCall[^=]+)=/p' \
            "$repo/etc/systemd/system/airgap-engine-$job.service" >> "$unit"
    fi
done

systemctl daemon-reload
systemctl start "$socket"
for mode in control backup offsite; do
    printf 'Testing %s.service\n' "$tag-$mode"
    systemctl start "$tag-$mode.service"
    systemctl stop "$tag-$mode.service"
    test -d "$storage/$mode.saved"
    test "$(<"$work/$mode-success")" = heartbeat
    if mountpoint --quiet "$work/mount"; then exit 1; fi
done
test "$(<"$work/control-stop")" = success
test "$(<"$work/backup-stop")" = success

printf 'Testing %s.service with a failed ExecStart\n' "$tag-failed"
if systemctl start "$tag-failed.service"; then
    printf '%s\n' 'Expected the failure fixture to fail' >&2
    exit 1
fi
test "$(<"$work/failed-start")" = start-exit-41
test "$(systemctl show --property=ExecMainStatus --value "$tag-failed.service")" = 41
test "$(<"$work/failed-stop")" = exit-code
test ! -e "$work/failed-success"
if mountpoint --quiet "$work/mount"; then exit 1; fi
printf '%s\n' 'Verified service hardening, writable mounted storage, Bash credential loading, loopback notifications and backup cleanup.'
