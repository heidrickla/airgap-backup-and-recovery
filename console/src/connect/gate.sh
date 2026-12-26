#!/bin/sh
# Airgap Backup & Recovery. Installed as /usr/local/lib/airgap/source.sh.
#
# Airgap's key on this server can start this file and nothing else. It takes one request from a
# fixed list and the program that answers it. It runs that program only if it is, byte for byte,
# one approved by an administrator's login (the file "approved": digest, size, whose), and
# nothing of the program is left behind afterwards.
set -uf
umask 077
LC_ALL=C
PATH=/usr/sbin:/usr/bin:/sbin:/bin
export LC_ALL PATH

APPROVED=/usr/local/lib/airgap/approved
RUN=/run/airgap-source

refuse() {
    printf '@error\t%s\n' "$1" >&2
    exit 3
}

[ "$(id -u)" = 0 ] || refuse not-root
IFS= read -r request || request=
IFS= read -r pin || pin=
case $request in
    identity | facts | estimate | cleanup | 'capture auto' | 'capture live') ;;
    *) refuse unknown-request ;;
esac
case $pin in
    '' | *[!0-9a-f]*) refuse not-approved ;;
esac
size=$(sed -n "s/^$pin \([0-9][0-9]*\) .*/\1/p" "$APPROVED" 2>/dev/null | head -n 1)
[ ${#pin} -eq 64 ] && [ -n "$size" ] || refuse not-approved
mkdir -p "$RUN" && chmod 700 "$RUN" || refuse no-work-space
# A run that was killed outright could not tidy up after itself. No run lasts a day.
find "$RUN" -mindepth 1 -maxdepth 1 -type d -name 'run.*' -mmin +1440 -exec rm -rf {} + 2>/dev/null
work=$(mktemp -d "$RUN/run.XXXXXX") || refuse no-work-space
trap 'rm -rf "${work:?}"' EXIT
trap 'exit 143' HUP INT TERM PIPE
head -c "$size" >"$work/source" 2>/dev/null || refuse no-work-space
sum=$(sha256sum <"$work/source") || refuse no-work-space
[ "${sum%% *}" = "$pin" ] || refuse not-approved
# The program removes this folder when it ends.
trap - EXIT HUP INT TERM PIPE
exec sh "$work/source" "$request" </dev/null
