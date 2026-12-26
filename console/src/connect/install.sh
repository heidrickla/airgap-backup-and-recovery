# shellcheck shell=sh
# Runs once, as root, on a server that is being connected. Every step can be repeated.
# @TAG@ names one connection as airgap:<system>:<key>, so another Airgap server's stays apart.
set -uf
umask 022
LC_ALL=C
PATH=/usr/sbin:/usr/bin:/sbin:/bin
export LC_ALL PATH
unset SUDO_COMMAND

TAG='@TAG@'
USER_NAME=airgap-backup
MARK='Airgap Backup'
FOLDER=/usr/local/lib/airgap
HOME_DIR=/home/$USER_NAME
RULE="$USER_NAME ALL=(root) NOPASSWD: $FOLDER/source.sh \"\""
NEW=

fail() {
    [ -z "$NEW" ] || rm -f "${NEW:?}"
    printf '@error\t%s\n' "$1"
    exit 3
}

have() {
    command -v "$1" >/dev/null 2>&1
}

# put <file> <mode>: standard input becomes the file, whole or not at all. sudo and sshd both
# pass over a name that ends like this one.
put() {
    NEW=$1.airgap-new
    cat >"$NEW" && chmod "$2" "$NEW" && mv -f "$NEW" "$1" || fail no-work-space
    NEW=
}

without_tag() {
    [ ! -e "$1" ] || grep -vF "$TAG" "$1"
}

account() {
    line=$(grep "^$USER_NAME:" /etc/passwd)
    if [ -n "$line" ]; then
        case $line in
            *":$MARK:$HOME_DIR:"*) return 0 ;;
            *) fail user-taken ;;
        esac
    fi
    # A password of * matches nothing. It is not the ! of a locked account, which some sshd
    # versions keep out even with a key.
    if have useradd; then
        useradd --system --user-group --create-home --home-dir "$HOME_DIR" --shell /bin/sh \
            --comment "$MARK" --password '*' "$USER_NAME" >/dev/null 2>&1 || fail no-user
    elif have adduser && have chpasswd; then
        addgroup -S "$USER_NAME" >/dev/null 2>&1
        adduser -S -D -h "$HOME_DIR" -s /bin/sh -g "$MARK" -G "$USER_NAME" "$USER_NAME" >/dev/null 2>&1 || fail no-user
        echo "$USER_NAME:*" | chpasswd -e >/dev/null 2>&1 || fail no-user
    else
        fail no-user
    fi
}

allow() {
    printf '%s\n' "$RULE" >"$FOLDER/rule.airgap-new" && chmod 440 "$FOLDER/rule.airgap-new" || fail no-work-space
    visudo -cf "$FOLDER/rule.airgap-new" >/dev/null 2>&1 || {
        rm -f "$FOLDER/rule.airgap-new"
        fail no-rule
    }
    [ -d /etc/sudoers.d ] || mkdir -m 750 /etc/sudoers.d || fail no-work-space
    put "/etc/sudoers.d/$USER_NAME" 440 <"$FOLDER/rule.airgap-new"
    rm -f "$FOLDER/rule.airgap-new"
}

# authorize <file> <command>: our line is added beside whatever the file already holds.
authorize() {
    keys=$1
    {
        without_tag "$keys"
        printf 'restrict,command="%s" %s %s\n' "$2" '@KEY@' "$TAG"
    } >"$FOLDER/keys.airgap-new" || fail no-work-space
    [ ! -L "$keys" ] || keys=$(readlink -f "$keys")
    mode=600
    [ "$USER_NAME" != "$LOGIN" ] || mode=644
    put "$keys" "$mode" <"$FOLDER/keys.airgap-new"
    rm -f "$FOLDER/keys.airgap-new"
    ! have restorecon || restorecon -RF "${1%/*}" >/dev/null 2>&1
}

main() {
    [ "$(id -u)" = 0 ] || fail not-root
    for tool in sha256sum head find mktemp flock awk sed; do
        have "$tool" || fail "no-$tool"
    done
    mkdir -p "$FOLDER" && chmod 755 "$FOLDER" || fail no-work-space
    {
        without_tag "$FOLDER/approved"
        echo '@PIN@ @SIZE@ @TAG@'
    } >"$FOLDER/list.airgap-new" || fail no-work-space
    put "$FOLDER/approved" 644 <"$FOLDER/list.airgap-new"
    rm -f "$FOLDER/list.airgap-new"
    gate | put "$FOLDER/source.sh" 755 || exit 3
    if have sudo && have visudo; then
        LOGIN=$USER_NAME
        account
        allow
        # The account owns none of this, so it cannot let anyone else in.
        mkdir -p "$HOME_DIR/.ssh" && chown -R 0:0 "$HOME_DIR" && chmod 755 "$HOME_DIR" "$HOME_DIR/.ssh" || fail no-work-space
        authorize "$HOME_DIR/.ssh/authorized_keys" "sudo -n $FOLDER/source.sh"
    else
        # Without sudo there is nothing that could hand a separate account the right to read
        # every file. The same key line on root's own account allows the same one program.
        LOGIN=root
        home=$(awk -F: '$1 == "root" {print $6}' /etc/passwd)
        [ -d "${home:-/root}" ] || fail no-work-space
        [ -d "${home:-/root}/.ssh" ] || mkdir -m 700 "${home:-/root}/.ssh" || fail no-work-space
        authorize "${home:-/root}/.ssh/authorized_keys" "$FOLDER/source.sh"
        # For root, OpenWrt's SSH service reads only this file.
        [ ! -e /etc/openwrt_release ] || authorize /etc/dropbear/authorized_keys "$FOLDER/source.sh"
    fi
    printf '@user\t%s\n' "$LOGIN"
    sshd=$(command -v sshd) && "$sshd" -T -C "user=$LOGIN,host=airgap,addr=192.0.2.1" 2>/dev/null |
        awk '$1 ~ /^(allowusers|allowgroups|denyusers|denygroups|authorizedkeysfile|pubkeyauthentication|permitrootlogin|authenticationmethods)$/ {print "@sshd\t" $0}'
    printf '@ok\n'
}

gate() {
    cat <<'AIRGAP-GATE'
@GATE@
AIRGAP-GATE
}
main </dev/null
