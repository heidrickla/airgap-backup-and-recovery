#!/bin/sh
# Airgap Backup & Recovery. Reads a Linux server for a backup. gate.sh starts it as root from a
# folder of its own under /run, and it removes that folder when it ends. The request is compared
# with a fixed list, so no part of it ever becomes a command, a path or an option.
#
# identity | facts | estimate | cleanup   answer on standard output
# capture auto | capture live             one tar stream per local filesystem on standard output,
#                                         what happened on standard error, in lines that start with @
set -uf
umask 077
LC_ALL=C
PATH=/usr/sbin:/usr/bin:/sbin:/bin
export LC_ALL PATH
unset TAR_OPTIONS TAPE

STATE=/var/lib/airgap-source
WORKER=/usr/local/libexec/airgap
RUN=/run/airgap-source
TAB=$(printf '\t')
WORK=${0%/*}

fail() {
    printf '@error\t%s\n' "$1" >&2
    exit 3
}

say() {
    printf '%s\n' "$*"
}

have() {
    command -v "$1" >/dev/null 2>&1
}

# limit <seconds> <command>: OpenWrt has no timeout, and an answer that is late beats none.
limit() {
    if have timeout; then
        timeout "$@"
    else
        shift
        "$@"
    fi
}

NICE=
! have nice || NICE='nice -n 10'

# OpenWrt's sort knows no -t, -k and -o.
in_order() {
    sort -u "$1" >"$1.sorted" && mv -f "$1.sorted" "$1" || fail no-work-space
}

# mountinfo writes a space, tab, newline and backslash in a path as \040, \011, \012 and \134.
plain() {
    printf '%b' "$(printf '%s' "$1" | sed 's/\\\([0-7][0-7][0-7]\)/\\0\1/g')"
}

escaped() {
    sed "s/\\\\/\\\\134/g; s/ /\\\\040/g; s/$TAB/\\\\011/g"
}

prepare() {
    [ "$(id -u)" = 0 ] || fail not-root
    case $WORK in
        "$RUN"/run.?*) ;;
        *) fail no-work-space ;;
    esac
}

# A snapshot is written here before it is made, so one that outlives its run (a killed script,
# a power cut) is found again by name and nothing has to be guessed from a pattern.
remember() {
    mkdir -p "$STATE" && chmod 700 "$STATE" && printf '%s\n' "$1" >>"$STATE/snapshots" && sync
}

drop_snapshot() {
    kind=${1%%|*}
    rest=${1#*|}
    place=${rest%%|*}
    name=${rest#*|}
    [ -n "$place" ] || return 1
    case $name in
        */*) return 1 ;;
        .airgap-snap-?* | airgap-snap-?*) ;;
        *) return 1 ;;
    esac
    case $kind in
        lvm)
            tries=0
            while grep -q " $RUN/$name " /proc/self/mounts; do
                umount "${RUN:?}/${name:?}" 2>/dev/null && continue
                tries=$((tries + 1))
                [ "$tries" -lt 10 ] || return 1
                sleep 1
            done
            rmdir "${RUN:?}/${name:?}" 2>/dev/null
            tries=0
            while lvs "$place/$name" >/dev/null 2>&1 9>&-; do
                lvremove -f "${place:?}/${name:?}" >/dev/null 2>&1 9>&- && continue
                tries=$((tries + 1))
                [ "$tries" -lt 10 ] || return 1
                sleep 1
            done
            ;;
        btrfs)
            where=$(plain "$place")
            [ ! -e "$where/$name" ] || btrfs subvolume delete "${where:?}/${name:?}" >/dev/null 2>&1
            [ ! -e "$where/$name" ]
            ;;
        zfs)
            if zfs list -H -t snapshot -o name "$place@$name" >/dev/null 2>&1; then
                zfs destroy "${place:?}@${name:?}" >/dev/null 2>&1
            fi
            ;;
        *) return 1 ;;
    esac
}

# Returns 1 while a snapshot is left, and keeps that one's line for the next attempt.
sweep() {
    [ -e "$STATE" ] || return 0
    [ -e "$STATE/snapshots" ] || : >"$STATE/snapshots"
    left=0
    : >"$STATE/snapshots.new"
    while IFS= read -r line; do
        [ -n "$line" ] || continue
        drop_snapshot "$line" || {
            printf '%s\n' "$line" >>"$STATE/snapshots.new"
            left=1
        }
    done <"$STATE/snapshots"
    mv "$STATE/snapshots.new" "$STATE/snapshots"
    [ "$left" = 1 ] || rm -rf "${STATE:?}"
    return "$left"
}

# The lock is held by an open file, so it ends with the last process of a run however it ends.
lock() {
    have flock || fail no-flock
    exec 9>"$RUN/lock" || fail no-work-space
    flock -n 9 || fail busy
}

finish() {
    status=$?
    trap '' HUP INT TERM PIPE
    trap - EXIT
    [ -z "${SWEEP:-}" ] || sweep >/dev/null 2>&1
    case $WORK in
        "$RUN"/run.?*) rm -rf "${WORK:?}" ;;
    esac
    exit "$status"
}

# A digest, so the machine id itself, which other programs treat as private, stays here.
identity() {
    for file in /etc/machine-id /var/lib/dbus/machine-id; do
        id=$(head -c 64 "$file" 2>/dev/null | tr -d '\n')
        case $id in
            *[!0-9a-f]*) continue ;;
        esac
        [ ${#id} -eq 32 ] || continue
        printf 'airgap-server-v1:%s' "$id" | sha256sum | cut -c1-64
        return 0
    done
    # A server without one still has the key it proves itself with over SSH.
    for file in /etc/ssh/ssh_host_ed25519_key.pub /etc/ssh/ssh_host_ecdsa_key.pub /etc/ssh/ssh_host_rsa_key.pub; do
        id=$(awk 'NR==1 {print $2}' "$file" 2>/dev/null)
        [ -n "$id" ] || continue
        printf 'airgap-server-key-v1:%s' "$id" | sha256sum | cut -c1-64
        return 0
    done
    # OpenWrt's SSH service, dropbear, keeps its key in a form only its own tool reads.
    id=$(dropbearkey -y -f /etc/dropbear/dropbear_ed25519_host_key 2>/dev/null | awk '$1 == "ssh-ed25519" {print $2; exit}')
    if [ -n "$id" ]; then
        printf 'airgap-server-key-v1:%s' "$id" | sha256sum | cut -c1-64
        return 0
    fi
    fail no-machine-id
}

# The id of the machine this system runs on, which its hypervisor knows too. A container would
# show the id of the machine around it. The kernel gives this number to its first process
# namespace alone, and every container has another one.
hardware() {
    [ "$(readlink /proc/self/ns/pid 2>/dev/null)" = 'pid:[4026531836]' ] || return 0
    id=$(head -c 64 /sys/class/dmi/id/product_uuid 2>/dev/null | tr -d '\n')
    [ -z "$id" ] || say "hardware$TAB$id"
}

# Writes "take|maybe|skip <mount> <type> <source> <major:minor> <why>" for every mount that
# holds this server's own data, and for every one left out that a person would miss.
mounts() {
    awk -v OFS="$TAB" '
        BEGIN {
            split("ext2 ext3 ext4 xfs btrfs zfs f2fs jfs reiserfs nilfs2 bcachefs vfat", a, " ")
            for (i in a) class[a[i]] = "local"
            split("nfs nfs4 cifs smb3 smbfs ncpfs ceph glusterfs 9p afs lustre gfs gfs2 ocfs2 beegfs virtiofs davfs pvfs2 orangefs", b, " ")
            for (i in b) class[b[i]] = "network"
            split("ntfs ntfs3 fuseblk exfat hfsplus ufs udf msdos", c, " ")
            for (i in c) class[c[i]] = "unsupported"
            split("fuse.lxcfs fuse.gvfsd-fuse fuse.portal fuse.snapfuse fuse.squashfuse fuse.fuse-overlayfs", d, " ")
            for (i in d) class[d[i]] = "pseudo"
            class["iso9660"] = "removable"
        }
        function kind(t) {
            if (t in class) return class[t]
            return t ~ /^fuse\./ ? "network" : "pseudo"
        }
        function inside(path, dir) {
            return dir == "/" || path == dir || index(path, dir "/") == 1
        }
        {
            dash = 0
            for (i = 7; i <= NF; i++) if ($i == "-") { dash = i; break }
            if (!dash) next
            n++
            if ($5 in at) hidden[at[$5]] = 1
            at[$5] = n
            dev[n] = $3; root[n] = $4; path[n] = $5; type[n] = $(dash + 1); source[n] = $(dash + 2)
        }
        function take(word, i) {
            taken++
            tdev[taken] = dev[i]; troot[taken] = root[i]
            done[i] = 1
            print word, path[i], type[i], source[i], dev[i], "-"
        }
        function skip(i, name, why) {
            done[i] = 1
            print "skip", name, type[i], "-", "-", why
        }
        function known(i, j) {
            for (j = 1; j <= taken; j++) {
                if (tdev[j] != dev[i]) continue
                if (type[i] == "btrfs" ? troot[j] == root[i] : inside(root[i], troot[j])) return 1
            }
            return 0
        }
        END {
            if ("/" in at) {
                i = at["/"]
                if (kind(type[i]) == "network") skip(i, "/", "network"); else take("take", i)
            }
            for (i = 1; i <= n; i++) {
                if (hidden[i] || done[i]) continue
                k = kind(type[i])
                if (k == "pseudo" || path[i] ~ /^\/run\/(airgap-source|containerd|docker|user|netns|credentials)\//) done[i] = 1
                else if (match(path[i], /^\/var\/lib\/(docker|containers|containerd|kubelet|lxd|incus)\//)) {
                    if (k == "local" && root[i] == "/") skip(i, substr(path[i], 1, RLENGTH - 1), "container")
                    done[i] = 1
                } else if (k != "local") skip(i, path[i], k)
            }
            for (i = 1; i <= n; i++) {
                if (hidden[i] || done[i] || (root[i] != "/" && type[i] != "btrfs")) continue
                if (known(i)) done[i] = 1; else take("take", i)
            }
            # What is left is a folder of a filesystem that is not itself mounted here, such as
            # a container volume. The caller keeps the folders and drops the single files.
            for (i = 1; i <= n; i++) {
                if (hidden[i] || done[i]) continue
                if (!known(i)) take("maybe", i)
            }
        }' /proc/self/mountinfo | sort -u | awk -F "$TAB" -v OFS="$TAB" '{print $2, $0}' | sort | cut -f 2-
}

# Disks the server cannot do without are never treated as removable: many small machines run
# from a USB disk or a card.
removable() {
    case $mount in
        / | /boot | /boot/* | /efi | /usr | /var | /home) return 1 ;;
    esac
    number=$dev
    case $number in
        0:*)
            number=$(stat -L -c '%t %T' "$source" 2>/dev/null) || return 1
            number=$((0x${number% *})):$((0x${number#* }))
            ;;
    esac
    node=$(readlink -f "/sys/dev/block/$number" 2>/dev/null) || return 1
    case $node in
        */usb[0-9]*) return 0 ;;
    esac
    [ ! -e "$node/partition" ] || node=${node%/*}
    [ "$(cat "$node/removable" 2>/dev/null)" = 1 ]
}

# A Btrfs subvolume inside another is a border tar does not cross, and systemd makes /srv and
# /var/lib/machines that way unasked. Each writable one becomes a stream of its own. Read-only
# ones are snapshots of data that is already here. $1 is a folder, $2 its escaped path.
nested() {
    have btrfs || return 0
    base=$(btrfs subvolume show "$1" 2>/dev/null | head -n 1)
    case $base in
        '' | / | '<FS_TREE>') base= ;;
        *) base=$base/ ;;
    esac
    btrfs subvolume list -o "$1" 2>/dev/null | sed -n 's/^.* path //p' >"$WORK/nested.$DEPTH"
    while IFS= read -r child; do
        child=${child#"$base"}
        folder=${1%/}/$child
        [ -d "$folder" ] && [ "$(stat -c %i "$folder")" = 256 ] || continue
        case $child in
            .airgap-snap-*) continue ;;
        esac
        name=${2%/}/$(printf '%s' "$child" | escaped)
        case $name in
            /var/lib/docker/* | /var/lib/containers/*)
                say "${name%"${name#/var/lib/*/}"}${TAB}btrfs${TAB}container" >>"$WORK/skip"
                continue
                ;;
        esac
        cut -f 1 "$WORK/take" | grep -qxF "$name" && continue
        [ "$(btrfs property get -ts "$folder" ro 2>/dev/null)" = ro=true ] && continue
        say "$name${TAB}btrfs$TAB$source$TAB$dev" >>"$WORK/take"
        say "$folder$TAB$name$TAB$source$TAB$dev" >>"$WORK/deeper"
    done <"$WORK/nested.$DEPTH"
}

# Fills $WORK/take (mount, type, source, device) and $WORK/skip (mount, type, why).
choose() {
    have awk || fail no-awk
    mounts >"$WORK/mounts" || fail no-mounts
    : >"$WORK/take"
    : >"$WORK/skip"
    while IFS=$TAB read -r word mount type source dev why; do
        [ "$word" = skip ] || {
            where=$(plain "$mount")
            if [ ! -d "$where" ]; then
                [ "$word" = maybe ] && continue
                word=skip why=hidden
            elif removable; then
                word=skip why=removable
            fi
        }
        if [ "$word" = skip ]; then
            say "$mount$TAB$type$TAB$why" >>"$WORK/skip"
        else
            say "$mount$TAB$type$TAB$source$TAB$dev" >>"$WORK/take"
        fi
    done <"$WORK/mounts"
    [ -s "$WORK/take" ] || fail no-filesystem
    DEPTH=0
    cp "$WORK/take" "$WORK/level"
    while [ "$DEPTH" -lt 8 ]; do
        : >"$WORK/deeper"
        while IFS=$TAB read -r mount type source dev; do
            [ "$type" = btrfs ] && nested "$(plain "$mount")" "$mount"
        done <"$WORK/level"
        [ -s "$WORK/deeper" ] || break
        awk -F "$TAB" -v OFS="$TAB" '{print $2, "btrfs", $3, $4}' "$WORK/deeper" >"$WORK/level"
        DEPTH=$((DEPTH + 1))
    done
    in_order "$WORK/take"
    in_order "$WORK/skip"
    [ "$(head -n 1 "$WORK/take" | cut -f 1)" = / ] || fail root-not-local
}

# How $mount can be read: sets METHOD, WHY when it is a live read, and what a snapshot needs.
method() {
    METHOD=live WHY='' VOLUME='' SIZE=0
    [ "$MODE" = auto ] || { WHY=requested; return; }
    case $type in
        vfat) WHY=unsupported; return ;;
        btrfs)
            have btrfs || { WHY=no-tool; return; }
            # Inode 256 is the top of a subvolume, the only thing Btrfs can take a snapshot of.
            [ "$(stat -c %i "$where" 2>/dev/null)" = 256 ] || { WHY=unsupported; return; }
            [ "$(df -kP "$where" | awk 'NR==2 {print $4}')" -gt 262144 ] || { WHY=no-room; return; }
            METHOD=btrfs VOLUME=$mount
            return
            ;;
        zfs)
            have zfs || { WHY=no-tool; return; }
            VOLUME=$(plain "$source")
            zfs list -H -o name "$VOLUME" >/dev/null 2>&1 && [ -d "$where/.zfs/snapshot" ] || { WHY=unsupported; return; }
            METHOD=zfs
            return
            ;;
    esac
    case $source in
        /dev/*) ;;
        *) WHY=unsupported; return ;;
    esac
    have lvs || { WHY=unsupported; return; }
    row=$(lvs --noheadings --separator '|' --units b --nosuffix \
        -o vg_name,lv_name,segtype,pool_lv,lv_size,vg_free "$source" 2>/dev/null 9>&- | head -n 1 | tr -d ' ')
    [ -n "$row" ] || { WHY=unsupported; return; }
    IFS='|' read -r group volume segment pool size free <<ROW
$row
ROW
    case $group$volume in
        '' | *[!A-Za-z0-9+_.-]*) WHY=unsupported; return ;;
    esac
    VOLUME=$group/$volume
    if [ "$segment" = thin ]; then
        used=$(lvs --noheadings -o data_percent,metadata_percent "$group/$pool" 2>/dev/null 9>&- |
            awk '{print ($1 > 90 || $2 > 90) ? "full" : "ok"}')
        [ "$used" = ok ] || { WHY=no-room; return; }
        METHOD=lvm-thin
        return
    fi
    # Room for a fifth of the volume to change while it is read, or what the group has left. In
    # whole MiB, since lvcreate refuses a number of bytes that is no whole number of sectors.
    SIZE=$((size / 5 / 1048576))
    [ "$SIZE" -le $((free / 1048576)) ] || SIZE=$((free / 1048576))
    least=$((size / 50 / 1048576))
    [ "$least" -ge 64 ] || least=64
    [ "$SIZE" -ge "$least" ] || { WHY=no-room; return; }
    METHOD=lvm
}

used_bytes() {
    if [ "$type" = overlay ] && [ "$COUNT" = no ]; then
        kb=0
    elif [ "$type" = overlay ]; then
        # A container's root reports the whole disk below it, so only counting tells its size.
        kb=$(limit 300 du -skx "$where" 2>/dev/null | cut -f 1)
    else
        case " $COUNTED " in
            *" $dev "*) kb=0 ;;
            *) kb=$(df -kP "$where" 2>/dev/null | awk 'NR==2 {print $3}') ;;
        esac
        # Every Btrfs subvolume reports its whole filesystem; count that once.
        COUNTED="$COUNTED $dev"
    fi
    case ${kb:-x} in
        *[!0-9]*) kb=0 ;;
    esac
    BYTES=$((kb * 1024))
}

filesystem_rows() {
    MODE=auto COUNTED='' COUNT=$1
    while IFS=$TAB read -r mount type source dev; do
        where=$(plain "$mount")
        method
        used_bytes
        say "fs$TAB$mount$TAB$type$TAB$METHOD$TAB${WHY:--}$TAB$BYTES"
    done <"$WORK/take"
}

tar_kind() {
    if ! have tar; then
        TAR=none
    elif ! tar --version 2>/dev/null | grep -q 'GNU tar'; then
        TAR=other
    elif ! tar --create --acls --xattrs '--xattrs-include=*' --file=/dev/null --directory=/ dev/null >/dev/null 2>&1; then
        TAR=limited
    else
        TAR=gnu
        return
    fi
    for PYTHON in /usr/libexec/platform-python python3; do
        have "$PYTHON" && "$PYTHON" -c 'import sys; sys.exit(sys.version_info < (3, 6))' 2>/dev/null || continue
        TAR=python
        return
    done
}

running() {
    set +f
    for file in /proc/[0-9]*/comm; do
        read -r name <"$file" || continue
        case $name in
            mysqld | mariadbd) say MySQL ;;
            postgres | postmaster) say PostgreSQL ;;
            mongod) say MongoDB ;;
            redis-server | valkey-server) say Redis ;;
            sqlservr) say 'SQL Server' ;;
            influxd) say InfluxDB ;;
            clickhouse-serv*) say ClickHouse ;;
            ora_pmon_*) say Oracle ;;
            cockroach) say CockroachDB ;;
            slapd) say OpenLDAP ;;
        esac
    done 2>/dev/null | sort -u
    set -f
}

release_value() {
    sed -n "s/^$1=//p" "$file" | head -n 1 | tr -d "\"'$TAB"
}

facts() {
    choose
    tar_kind
    PRETTY=Linux FAMILY=
    for file in /etc/os-release /usr/lib/os-release; do
        [ -r "$file" ] || continue
        PRETTY=$(release_value PRETTY_NAME)
        FAMILY="$(release_value ID) $(release_value ID_LIKE)"
        break
    done
    identity >"$WORK/identity" || exit 3
    say "id$TAB$(cat "$WORK/identity")"
    hardware
    say "name$TAB$(uname -n)"
    say "os$TAB${PRETTY:-Linux}"
    say "family$TAB$FAMILY"
    say "kernel$TAB$(uname -sr)"
    say "arch$TAB$(uname -m)"
    say "tar$TAB$TAR"
    filesystem_rows no
    sed "s/^/skip$TAB/" "$WORK/skip"
    running | sed "s/^/database$TAB/"
    for tool in docker podman; do
        have "$tool" || continue
        count=$(limit 10 "$tool" ps -q 2>/dev/null | wc -l)
        [ "$count" -eq 0 ] || say "containers$TAB$tool$TAB$((count))"
    done
    # Airgap's own backup program, on a computer that has it: how its backups went.
    if [ -e "$WORKER/pushed" ]; then
        report=$(limit 20 "$WORKER/airgap-console" backup-progress observe airgap-engine-tree-backup.service 2>/dev/null | head -c 5000 | tr -d "$TAB\n")
        [ -z "$report" ] || say "program$TAB$report"
    fi
    say end
}

snapshot() {
    label=airgap-snap-$TOKEN-$index
    case $METHOD in
        btrfs)
            remember "btrfs|$mount|.$label"
            DIR=$where/.$label
            btrfs subvolume snapshot -r "$where" "$DIR" >/dev/null 2>&1
            ;;
        zfs)
            remember "zfs|$VOLUME|$label"
            DIR=$where/.zfs/snapshot/$label
            zfs snapshot "$VOLUME@$label" >/dev/null 2>&1 && [ -d "$DIR/." ]
            ;;
        *)
            remember "lvm|${VOLUME%%/*}|$label"
            DIR=$RUN/$label
            mkdir -p "$DIR" || return 1
            if [ "$METHOD" = lvm ]; then
                lvcreate --yes --snapshot --size "${SIZE}m" --name "$label" "$VOLUME" >/dev/null 2>&1 9>&- || return 1
            else
                lvcreate --yes --snapshot --setactivationskip n --name "$label" "$VOLUME" >/dev/null 2>&1 9>&- || return 1
            fi
            options=ro,nodev,nosuid,noexec
            # A snapshot carries the UUID of the filesystem it was taken from, which XFS refuses.
            [ "$type" != xfs ] || options=$options,nouuid
            mount -t "$type" -o "$options" "/dev/${VOLUME%%/*}/$label" "$DIR" 2>/dev/null
            ;;
    esac
}

archive() {
    set -- --create --file=- --blocking-factor=20 --format=posix --sparse --numeric-owner --acls --xattrs '--xattrs-include=*' \
        --one-file-system --anchored --no-wildcards --exclude=./run/airgap-source
    if [ "$METHOD" = btrfs ]; then
        set -- "$@" "--exclude=./.airgap-snap-$TOKEN-$index"
    fi
    # Even root may not look into another user's FUSE mount, and tar would call that an error.
    awk '$3 ~ /^fuse/ {print $2}' /proc/self/mounts >"$WORK/fuse"
    while read -r fuse; do
        if [ "$mount" = / ]; then
            inside=.$fuse
        else
            case $fuse in
                "$mount"/*) inside=.${fuse#"$mount"} ;;
                *) continue ;;
            esac
        fi
        set -- "$@" "--exclude=$(plain "$inside")"
    done <"$WORK/fuse"
    # The contents of a swap file in use are worthless after a restart, and it can be large.
    while read -r swap kind rest; do
        [ "$kind" = file ] || continue
        if [ "$mount" = / ]; then
            inside=.$swap
        else
            case $swap in
                "$mount"/*) inside=.${swap#"$mount"} ;;
                *) continue ;;
            esac
        fi
        set -- "$@" "--exclude=$(plain "$inside")"
    done </proc/swaps
    if [ "$TAR" = python ]; then
        # The same paths, without tar's options around them.
        for word; do
            shift
            case $word in
                --exclude=*) set -- "$@" "${word#--exclude=}" ;;
            esac
        done
        $NICE "$PYTHON" -I "$WORK/tar.py" "$DIR" "$@"
    else
        # By its path: OpenWrt's nice prefers the short tar inside itself.
        $NICE "$(command -v tar)" "$@" --directory="$DIR" .
    fi
}

capture() {
    tar_kind
    case $TAR in
        gnu) ;;
        python) sed '1,/^#AIRGAP-PYTHON$/d' "$0" >"$WORK/tar.py" || fail no-work-space ;;
        *) fail "tar-$TAR" ;;
    esac
    lock
    SWEEP=yes
    sweep || say "@leftover" >&2
    choose
    TOKEN=$(head -c 32 /dev/urandom | sha256sum | cut -c 1-12)
    identity >"$WORK/identity" || exit 3
    say "@identity$TAB$(cat "$WORK/identity")" >&2
    # Every snapshot is taken before the first file is read, so the filesystems of one server
    # are as close to the same moment as they can be.
    index=0
    while IFS=$TAB read -r mount type source dev; do
        where=$(plain "$mount")
        method
        DIR=$where
        if [ "$METHOD" != live ] && ! snapshot; then
            METHOD=live WHY=failed DIR=$where
        fi
        say "$METHOD$TAB${VOLUME:--}$TAB$DIR" >"$WORK/how.$index"
        say "@fs$TAB$index$TAB$mount$TAB$type$TAB$METHOD$TAB${WHY:--}" >&2
        index=$((index + 1))
    done <"$WORK/take"
    sed "s/^/@skip$TAB/" "$WORK/skip" >&2
    running | sed "s/^/@database$TAB/" >&2
    if have lsblk; then
        lsblk -r -n -o NAME,SIZE,TYPE,FSTYPE,UUID,MOUNTPOINT 2>/dev/null | head -n 200 | sed "s/^/@disk$TAB/" >&2
    fi
    if [ -d /sys/firmware/efi ]; then say "@boot${TAB}uefi" >&2; else say "@boot${TAB}bios" >&2; fi
    index=0
    while IFS=$TAB read -r mount type source dev; do
        METHOD=$(cut -f 1 "$WORK/how.$index")
        VOLUME=$(cut -f 2 "$WORK/how.$index")
        DIR=$(cut -f 3- "$WORK/how.$index")
        say "@begin$TAB$index" >&2
        archive </dev/null
        code=$?
        [ "$code" -le 2 ] || fail tar-stopped
        if [ "$METHOD" = lvm ]; then
            case $(lvs --noheadings -o lv_attr "${VOLUME%%/*}/airgap-snap-$TOKEN-$index" 2>/dev/null 9>&- | tr -d ' ') in
                ????[IS]*) fail snapshot-full ;;
            esac
        fi
        say "@end$TAB$index$TAB$code" >&2
        index=$((index + 1))
    done <"$WORK/take"
    sweep || say "@leftover" >&2
    say "@done$TAB$index" >&2
}

request=${1:-}
trap finish EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 141' PIPE
trap 'exit 143' TERM
case $request in
    identity)
        prepare
        identity
        ;;
    facts)
        prepare
        facts
        ;;
    estimate)
        prepare
        choose
        filesystem_rows yes
        say end
        ;;
    'capture auto')
        prepare
        MODE=auto
        capture
        ;;
    'capture live')
        prepare
        MODE=live
        capture
        ;;
    cleanup)
        prepare
        lock
        sweep || fail snapshot-left
        say clean
        ;;
    *) fail unknown-request ;;
esac
exit 0
# What follows is source_tar.py, for servers without GNU tar.
#AIRGAP-PYTHON
