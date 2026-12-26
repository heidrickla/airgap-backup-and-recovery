# shellcheck shell=sh
# Runs once, as root, on the Proxmox node a person entered, with Airgap's program on standard
# input. Every step can be repeated. Everything it makes is in one folder on each node, and one
# marked line that lets Airgap's key start that program and nothing else. Where it cannot finish
# it takes its part away again, or says that some of it is left.
set -uf
umask 077
LC_ALL=C
PATH=/usr/sbin:/usr/bin:/sbin:/bin
export LC_ALL PATH

ID='@ID@'
BASE=/var/lib/airgap
FOLDER=$BASE/$ID
PROGRAM=$FOLDER/airgap-console

fail() {
    printf '@error\t%s\n' "$1"
    exit 3
}

undo() {
    rm -rf "$FOLDER" || printf '@left\t%s\n' "$(hostname -s)"
    fail "$1"
}

# The same words here and on the other nodes. The program arrives on standard input.
PUT="umask 077
mkdir -p $BASE && chmod 755 $BASE && mkdir -p $FOLDER $FOLDER/spool && chmod 755 $FOLDER &&
cat >$PROGRAM.new && echo '@SHA@  $PROGRAM.new' | sha256sum -c --status &&
chmod 755 $PROGRAM.new && mv -f $PROGRAM.new $PROGRAM"

[ "$(id -u)" = 0 ] || fail not-root
command -v pveum >/dev/null && command -v vzdump >/dev/null || fail not-proxmox
[ "$(uname -m)" = '@ARCH@' ] || fail other-cpu
sh -c "$PUT" || undo no-space
"$PROGRAM" --help >/dev/null 2>&1 </dev/null || undo cannot-run

# In a cluster this file is a link to one that all nodes share.
[ -d /root/.ssh ] || mkdir -m 700 /root/.ssh || undo no-space
keys=/root/.ssh/authorized_keys
[ ! -L "$keys" ] || keys=$(readlink -f "$keys") || undo no-space
{
    [ ! -e "$keys" ] || grep -vF "airgap:$ID" "$keys"
    printf 'restrict,command="%s native-request proxmox %s/spool%s" %s airgap:%s\n' \
        "$PROGRAM" "$FOLDER" '@STORAGE@' '@KEY@' "$ID"
} >"$keys.airgap-new" && mv -f "$keys.airgap-new" "$keys" || { rm -f "$keys.airgap-new"; undo no-space; }

here=$(hostname -s)
while read -r node address; do
    [ -n "$node" ] || continue
    if [ "$node" = "$here" ]; then
        printf '@node\t%s\t-\n' "$node"
        continue
    fi
    # Proxmox nodes already sign in to each other as root, each with a host key they agreed on.
    known=/etc/pve/nodes/$node/ssh_known_hosts
    [ -e "$known" ] || known=/etc/ssh/ssh_known_hosts
    set -- ssh -o BatchMode=yes -o ConnectTimeout=8 -o StrictHostKeyChecking=yes \
        -o "HostKeyAlias=$node" -o "UserKnownHostsFile=$known" "root@$address"
    if [ "$("$@" uname -m </dev/null 2>/dev/null)" != '@ARCH@' ]; then
        printf '@missed\t%s\n' "$node"
    elif "$@" "$PUT" <"$PROGRAM" >/dev/null 2>&1 &&
        host=$("$@" 'cat /etc/ssh/ssh_host_ed25519_key.pub' </dev/null 2>/dev/null); then
        printf '@node\t%s\t%s\n' "$node" "$host"
    elif "$@" "rm -rf $FOLDER" </dev/null >/dev/null 2>&1; then
        printf '@missed\t%s\n' "$node"
    else
        printf '@left\t%s\n' "$node"
    fi
done <<'AIRGAP-NODES'
@NODES@
AIRGAP-NODES
printf '@ok\n'
