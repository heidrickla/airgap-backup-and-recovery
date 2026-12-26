# shellcheck shell=sh
# Runs once, as root, on the computer that gets, updates or loses Airgap's backup program.
# The last line of what it prints is @ok. Until then every change is taken back, also when the
# connection drops, so a push that fails leaves the computer as it was.
set -uf
umask 022
LC_ALL=C
PATH=/usr/sbin:/usr/bin:/sbin:/bin
export LC_ALL PATH

VERB='@VERB@'
SERVICE='@SERVICE@'
TIMERS='@TIMERS@'
BIN=/usr/local/libexec/airgap
KEEP=/usr/local/libexec/.airgap-before
UNITS=/etc/systemd/system
SETTINGS=/etc/airgap-engine
SECRETS=$SETTINGS/workstation-credentials
DATA=/var/lib/airgap-engine
# The names of everything it can have running, for systemctl to match.
RUNS='airgap-engine-tree-* airgap-workstation-request@* airgap-workstation-full@*'
TAB=$(printf '\t')
CHANGING=
LEFT=

fail() {
    printf '@error\t%s\n' "$1"
    exit 3
}

# Everything a push may write, and nothing else.
paths() {
    printf '%s\n' "$BIN"
    outside
}

outside() {
    # shellcheck disable=SC2043 # Airgap puts the list in
    for unit in @UNITS@; do
        printf '%s\n' "$UNITS/$unit"
    done
    printf '%s\n' "$SETTINGS/workstation.json" "$SECRETS/airgap-workstation-b2.json" "$SECRETS/airgap-workstation-store-key"
}

# The folders that a push had to make, inner ones first. It leaves the others in place.
missing() {
    for folder in "$SECRETS" "$SETTINGS" "${BIN%/*}"; do
        [ -d "$folder" ] || printf '%s\n' "$folder"
    done
}

running() {
    systemctl list-units --plain --no-legend --state="$1" $RUNS 2>/dev/null
}

# Takes the program off and looks whether it is gone. If not, LEFT says why, and the note of what
# the push made is still there, so the same request can be repeated.
clear_paths() {
    LEFT="still-running"
    made=$(cat "$BIN/pushed" 2>/dev/null)
    systemctl disable --now $TIMERS >/dev/null 2>&1
    systemctl stop $RUNS >/dev/null 2>&1
    still=$(running active,activating,deactivating,reloading) && [ -z "$still" ] || return 1
    LEFT=
    for unit in $TIMERS; do
        gone "$UNITS/timers.target.wants/$unit"
    done
    for path in $(outside) "$BIN/airgap-engine" "$BIN/airgap-console"; do
        gone "$path"
    done
    systemctl daemon-reload || LEFT=program-left
    [ -n "$LEFT" ] || gone "$BIN"
    [ -z "$LEFT" ] || return 1
    for folder in $made; do
        rmdir "$folder" 2>/dev/null
    done
    systemctl reset-failed $RUNS >/dev/null 2>&1
    return 0
}

gone() {
    rm -rf "${1:?}" 2>/dev/null
    [ ! -e "$1" ] && [ ! -L "$1" ] || LEFT=program-left
}

save() {
    rm -rf "${KEEP:?}.part"
    MADE=$(cat "$BIN/pushed" 2>/dev/null || missing)
    mkdir -p "${BIN%/*}" && mkdir -m 700 "$KEEP.part" || fail no-work-space
    paths | while IFS= read -r path; do
        [ -e "$path" ] || continue
        cp -a --parents "$path" "$KEEP.part" || exit 1
    done || fail no-work-space
    for unit in $TIMERS; do
        ! systemctl is-enabled "$unit" >/dev/null 2>&1 || echo "$unit" >>"$KEEP.part/enabled"
    done
    [ ! -e "$DATA" ] || : >"$KEEP.part/data"
    printf '%s\n' "$MADE" >"$KEEP.part/made" || fail no-work-space
    sync
    # From here on the copy is whole, and a push that finds one knows it has to go back first.
    mv "$KEEP.part" "$KEEP" || fail no-work-space
    CHANGING=yes
}

go_back() {
    [ -d "$KEEP" ] || return 0
    # A push that stopped before it wrote this down has made nothing but the copy's own folder.
    [ -e "$BIN/pushed" ] || [ ! -e "$KEEP/made" ] || { mkdir -p "$BIN" && cp "$KEEP/made" "$BIN/pushed"; }
    clear_paths || return 1
    [ -e "$KEEP/data" ] || rm -rf "${DATA:?}"
    for top in usr etc; do
        [ ! -d "$KEEP/$top" ] || cp -a "$KEEP/$top" / || return 1
    done
    systemctl daemon-reload
    if [ -s "$KEEP/enabled" ]; then
        while IFS= read -r unit; do
            systemctl enable --now "$unit" >/dev/null 2>&1
        done <"$KEEP/enabled"
    fi
    made=$(cat "$KEEP/made" 2>/dev/null)
    rm -rf "${KEEP:?}"
    case $made in
        *"${BIN%/*}"*) rmdir "${BIN%/*}" 2>/dev/null ;;
    esac
    return 0
}

leave() {
    status=$?
    trap '' HUP INT TERM PIPE
    trap - EXIT
    [ -z "$CHANGING" ] || go_back || printf '@error\tnot-back\n'
    rm -rf "${KEEP:?}.part"
    case ${MADE:-} in
        *"${BIN%/*}"*) rmdir "${BIN%/*}" 2>/dev/null ;;
    esac
    # shellcheck disable=SC2043 # Airgap puts the list in
    for sent in @SENT@; do
        rm -rf "${sent%/*}"
    done
    exit "$status"
}

# take <sent file> <sha256> <name>: only root can change the copy that is checked and kept.
take() {
    cp "$1" "$BIN/$3.new" || fail no-work-space
    sum=$(sha256sum <"$BIN/$3.new")
    [ "${sum%% *}" = "$2" ] || fail not-approved
    chmod 755 "$BIN/$3.new" && mv -f "$BIN/$3.new" "$BIN/$3" || fail no-work-space
    "$BIN/$3" --help >/dev/null 2>&1 </dev/null || fail wrong-machine
}

# secret <name>: standard input is kept only in a form that this computer alone can read.
secret() {
    mkdir -p "$SECRETS" && chmod 700 "$SECRETS" || fail no-work-space
    base64 -d | systemd-creds encrypt --name="$1" - "$SECRETS/$1" >/dev/null 2>&1 || fail no-systemd-creds
    chmod 600 "$SECRETS/$1"
}

state() {
    systemctl show -p "$1" --value "$SERVICE" 2>/dev/null
}

# Starts the first run and waits for the program's own account of it: a run that is still going
# after a few seconds, or one that ended well. systemd forgets a run that ended well at once, so
# how it ended comes from the command that started it.
report() {
    systemctl start "$SERVICE" >/dev/null 2>&1 9>&- &
    starting=$!
    tries=0
    while :; do
        sleep 1
        if ! kill -0 "$starting" 2>/dev/null; then
            wait "$starting" || return 1
            break
        fi
        tries=$((tries + 1))
        if [ "$tries" -ge 5 ] && [ "$(state ActiveState)" = activating ]; then
            # Only the waiting stops. The run goes on.
            kill "$starting" 2>/dev/null
            break
        fi
        [ "$tries" -lt 90 ] || return 1
    done
    text=$("$BIN/airgap-console" backup-progress observe "$SERVICE" 2>/dev/null) || return 1
    case $text in
        '{"observed_at":'*) printf '@report\t%s\n' "$text" ;;
        *) return 1 ;;
    esac
}

main() {
    [ "$(id -u)" = 0 ] || fail not-root
    [ -d /run/systemd/system ] || fail no-systemd
    for tool in sha256sum base64 flock; do
        command -v "$tool" >/dev/null 2>&1 || fail "no-$tool"
    done
    exec 9>/run/airgap-push.lock
    flock -n 9 || fail push-busy
    [ ! -d "$KEEP" ] || go_back || fail "${LEFT:-no-work-space}"
    busy=$(running activating) && [ -z "$busy" ] || fail worker-busy
    if [ "$VERB" = remove ]; then
        # Without the note of a push, files of these names belong to the package that is there.
        [ -e "$BIN/pushed" ] || [ ! -e /usr/bin/airgap-engine ] || { echo @ok; return; }
        clear_paths || fail "$LEFT"
        # Its own snapshots are the only other thing it leaves on the computer's disks.
        if command -v zfs >/dev/null 2>&1; then
            zfs list -H -t snapshot -o name 2>/dev/null | grep -c '@airgap-' | sed "s/^/@snapshots$TAB/"
        fi
        rm -f /run/airgap-push.lock
        echo @ok
        return
    fi
    [ ! -e "$BIN" ] || [ -e "$BIN/pushed" ] || fail not-ours
    [ ! -e /usr/bin/airgap-engine ] || fail packaged
    save
    mkdir -p "$BIN" && printf '%s\n' "$MADE" >"$BIN/pushed" || fail no-work-space
@TAKE@
@FILES@
    ! command -v restorecon >/dev/null 2>&1 || restorecon -RF "$BIN" "$UNITS" "$SETTINGS" >/dev/null 2>&1
    systemctl daemon-reload || fail no-start
    report || {
        journalctl -q "_SYSTEMD_INVOCATION_ID=$(state InvocationID)" -n 1 -o cat 2>/dev/null | tr -d "$TAB" | cut -c 1-300 | sed "s/^/@why$TAB/"
        fail no-start
    }
    systemctl enable --now $TIMERS >/dev/null 2>&1 || fail no-start
    # Nobody hears this if the connection is gone, and then the push is taken back.
    echo @started
    CHANGING=
    rm -rf "${KEEP:?}"
    rm -f /run/airgap-push.lock
    echo @ok
}

trap leave EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 141' PIPE
trap 'exit 143' TERM
main </dev/null
