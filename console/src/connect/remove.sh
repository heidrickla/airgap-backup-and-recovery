# shellcheck shell=sh
# Runs once, as root, on a server whose connection is being removed. @DROP@ and @KEEP@ are the
# start of the tags to take off and one of them to leave. Everything goes when no Airgap
# connection is left. Backups are elsewhere and are not touched.
set -uf
umask 022
LC_ALL=C
PATH=/usr/sbin:/usr/bin:/sbin:/bin
export LC_ALL PATH

DROP='@DROP@'
KEEP='@KEEP@'
USER_NAME=airgap-backup
MARK='Airgap Backup'
FOLDER=/usr/local/lib/airgap
HOME_DIR=/home/$USER_NAME

fail() {
    printf '@error\t%s\n' "$1"
    exit 3
}

# Takes our lines out of a file and leaves the rest of it as it was.
prune() {
    [ -f "$1" ] && grep -qF "$DROP" "$1" || return 0
    real=$(readlink -f "$1") && cp -p "$real" "$real.airgap-new" || fail no-work-space
    awk -v drop="$DROP" -v keep="$KEEP" 'index($0, drop) == 0 || (keep != "" && index($0, keep) > 0)' "$1" >"$real.airgap-new" &&
        mv -f "$real.airgap-new" "$real" || fail no-work-space
    ! command -v restorecon >/dev/null 2>&1 || restorecon -F "$real" >/dev/null 2>&1
}

has() {
    opkg list-installed "$1" 2>/dev/null | grep -q "^$1 "
}

# Takes GNU tar and what came with it away again if Airgap put it there. What another package
# needs by now stays.
spare_tar() {
    said=
    # shellcheck disable=SC2046 # the words of the note are the arguments
    set -- $(cat "$FOLDER/installed" 2>/dev/null)
    case ${1:-} in
        apk) said=$(apk del --wait 60 .airgap-tar 2>&1) && return ;;
        opkg)
            shift
            # opkg refuses a package that another one needs, so each round frees the next ones.
            while [ $# -gt 0 ]; do
                before=$#
                left=
                for name in "$@"; do
                    has "$name" || continue
                    answer=$(opkg remove "$name" 2>&1)
                    ! has "$name" || { left="$left $name" && said=$answer; }
                done
                set -- $left
                [ $# -lt "$before" ] || break
            done
            [ $# -gt 0 ] || return
            ;;
        *) return ;;
    esac
    case $said in
        *'depended upon'* | *'No such package'*) return ;;
    esac
    printf '%s\n' "$said" | tail -n 1 | tr '\t' ' ' | cut -c 1-300 | sed "s/^/@why$(printf '\t')/"
    fail tar-left
}

# Whether a backup or a check of ours is reading this server. It runs as root, not as the user.
reading() {
    set +f
    cat /proc/[0-9]*/cmdline 2>/dev/null | tr '\0' '\n' | grep -q '^/run/airgap-source/run\.[^/]*/source$'
    found=$?
    set -f
    return "$found"
}

# The processes of the user with the id $1.
processes() {
    set +f
    grep -sH '^Uid:' /proc/[0-9]*/status | awk -F '[/:\t]+' -v id="$1" '$6 == id || $7 == id || $8 == id {print $3}'
    set -f
}

# Waits until nothing runs as our user. Its key is off, so nothing new signs in. A check of ours
# ends by itself, and a backup is never ended here. After the last session systemd keeps a
# manager for the user for a while, which nobody needs any more.
wait_for_end() {
    id=$(awk -F: -v name="$USER_NAME" '$1 == name {print $3}' /etc/passwd)
    seconds=0
    while :; do
        busy=
        ! reading || busy=yes
        all=$(processes "$id")
        for process in $all; do
            grep -qsF "/user@$id.service" "/proc/$process/cgroup" || busy=yes
        done
        [ -n "$busy$all" ] || return 0
        [ -n "$busy" ] || systemctl stop --no-block "user@$id.service" >/dev/null 2>&1
        [ "$seconds" -lt 20 ] || break
        sleep 1
        seconds=$((seconds + 1))
    done
    [ -z "$busy" ] || fail user-busy
}

main() {
    [ "$(id -u)" = 0 ] || fail not-root
    root=$(awk -F: '$1 == "root" {print $6}' /etc/passwd)
    prune "${root:-/root}/.ssh/authorized_keys"
    prune /etc/dropbear/authorized_keys
    prune "$HOME_DIR/.ssh/authorized_keys"
    prune "$FOLDER/approved"
    if [ ! -s "$FOLDER/approved" ]; then
        rm -f "/etc/sudoers.d/$USER_NAME" "/etc/sudoers.d/$USER_NAME.airgap-new"
        case $(grep "^$USER_NAME:" /etc/passwd) in
            *":$MARK:$HOME_DIR:"*)
                wait_for_end
                if command -v userdel >/dev/null 2>&1; then
                    userdel "$USER_NAME" >/dev/null 2>&1
                else
                    deluser "$USER_NAME" >/dev/null 2>&1
                fi
                ! grep -q "^$USER_NAME:" /etc/passwd || fail user-left
                command -v groupdel >/dev/null 2>&1 && groupdel "$USER_NAME" >/dev/null 2>&1
                command -v delgroup >/dev/null 2>&1 && delgroup "$USER_NAME" >/dev/null 2>&1
                rm -rf /home/airgap-backup
                ;;
        esac
        spare_tar
        # A setup that ran out of room can have left a part of any of these.
        for name in installed said approved source.sh list keys rule; do
            rm -f "$FOLDER/$name" "$FOLDER/$name.airgap-new"
        done
        rmdir "$FOLDER" 2>/dev/null
        rm -rf /run/airgap-source
    fi
    printf '@ok\n'
}
main </dev/null
