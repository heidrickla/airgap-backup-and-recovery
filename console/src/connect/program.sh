# shellcheck shell=sh
# Runs once, as root, on a computer that is to get Airgap's backup program: which file systems
# the program can back up. It changes nothing.
set -uf
LC_ALL=C
PATH=/usr/sbin:/usr/bin:/sbin:/bin
export LC_ALL PATH
TAB=$(printf '\t')

[ "$(id -u)" = 0 ] || {
    printf '@error\tnot-root\n'
    exit 3
}
# The program calls it by this path.
[ -x /usr/sbin/zfs ] || {
    printf '@error\tno-zfs\n'
    exit 3
}
/usr/sbin/zfs list -H -t filesystem -o mounted,name,mountpoint 2>/dev/null |
    while IFS=$TAB read -r mounted name mountpoint; do
        case $mounted:$mountpoint in
            # The parts of containers are made again from their images.
            yes:/var/lib/docker* | yes:/var/lib/containers*) ;;
            yes:/*) printf '@zfs\t%s\t%s\n' "$name" "$mountpoint" ;;
        esac
    done
echo @ok
