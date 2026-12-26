# shellcheck shell=sh
# Runs once, as root, on a server whose own tar cannot save owners, access lists and links.
# It installs GNU tar with the server's package manager and writes down what that added, so that
# remove.sh takes away what Airgap installed and nothing else.
set -uf
umask 022
LC_ALL=C
PATH=/usr/sbin:/usr/bin:/sbin:/bin
export LC_ALL PATH

NOTE=/usr/local/lib/airgap/installed
SAID=/usr/local/lib/airgap/said.airgap-new

fail() {
    # The first line that complains names the cause. Those after it name what followed from it.
    if [ -s "$SAID" ]; then
        why=$(grep -i 'warning\|error\|failed\|cannot\|unable' "$SAID" | head -n 1)
        [ -n "$why" ] || why=$(tail -n 1 "$SAID")
        printf '%s\n' "$why" | tr '\t' ' ' | cut -c 1-300 | sed "s/^/@why$(printf '\t')/"
    fi
    rm -f "$SAID"
    printf '@error\t%s\n' "$1"
    exit 3
}

full() {
    tar --version 2>/dev/null | grep -q 'GNU tar'
}

names() {
    opkg list-installed 2>/dev/null | cut -d ' ' -f 1
}

note() {
    echo "$1" >"$NOTE" || fail no-work-space
}

main() {
    [ "$(id -u)" = 0 ] || fail not-root
    if full; then
        printf '@ok\n'
        return
    fi
    # The note comes first. A setup that fails or breaks off is taken back by remove.sh too.
    if command -v apk >/dev/null 2>&1; then
        # Under a name of its own: an administrator who adds tar later keeps it.
        note apk
        apk add --no-cache --wait 60 --virtual .airgap-tar tar >"$SAID" 2>&1
    elif command -v opkg >/dev/null 2>&1; then
        # opkg does not tell reliably what it added along with tar, so the lists are compared.
        ours=$(sed -n 's/^opkg //p' "$NOTE" 2>/dev/null)
        before=$(names)
        note "opkg ${ours:-tar}"
        opkg update >"$SAID" 2>&1 && opkg install tar >"$SAID" 2>&1
        for name in $(names); do
            case " $(echo $before $ours) " in
                *" $name "*) ;;
                *) ours="$ours $name" ;;
            esac
        done
        note "opkg ${ours:-tar}"
    else
        fail no-manager
    fi
    full || fail no-tar
    rm -f "$SAID"
    printf '@ok\n'
}
main </dev/null
