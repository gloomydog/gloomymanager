#!/bin/sh
# SMB 共有を、アクセス時に自動でマウントされるように設定する。
# 使い方: sudo sh setup-cifs.sh //server/share /mnt/nas
# 設定済みの共有に対してもう一度実行すると、ユーザー名とパスワードだけを入力し直せる。
set -eu

die() { echo "error: $*" >&2; exit 1; }

[ $# -eq 2 ] || die "usage: sudo sh $0 //server/share /mnt/name"
share=$1 dir=$2
[ "$(id -u)" -eq 0 ] || die "run this with sudo"
case $share in *[!A-Za-z0-9._/\$-]*) die "unsupported character in $share" ;; //?*/?*) ;; *) die "share must look like //server/share" ;; esac
case $dir in *[!A-Za-z0-9._/-]*) die "unsupported character in $dir" ;; /?*) ;; *) die "mount point must be an absolute path" ;; esac
command -v mount.cifs >/dev/null || die "install cifs-utils first"
cred=/etc/cifs-$(basename "$dir").cred

# /etc/fstab で $dir に設定済みの共有 (なければ空)
current=$(awk -v d="$dir" '$1 !~ /^#/ && $2 == d { print $1; exit }' /etc/fstab)
if [ "$current" = "$share" ] && grep -qF "credentials=$cred," /etc/fstab; then
    update=1
    echo "$share is already set up: updating the user name and password only."
elif [ -n "$current" ]; then
    die "$dir is already in /etc/fstab"
else
    update=0
    if [ -d "$dir" ] && [ -n "$(ls -A "$dir")" ]; then die "$dir is not empty"; fi
    [ ! -e "$cred" ] || die "$cred already exists"
fi

uid=${SUDO_UID:-0} gid=${SUDO_GID:-0}

printf 'SMB user name: '
read -r user
[ -n "$user" ] || die "no user name"
printf 'SMB password (not shown): '
trap 'stty echo 2>/dev/null || true' EXIT
trap 'exit 1' INT TERM
stty -echo 2>/dev/null || true
IFS= read -r pass
stty echo 2>/dev/null || true
echo

save_cred() {
    (umask 077; printf 'username=%s\npassword=%s\n' "$user" "$pass" >"$cred")
    unset pass
}
automount=$(systemd-escape -p --suffix=automount "$dir")
mount=$(systemd-escape -p --suffix=mount "$dir")

if [ "$update" -eq 1 ]; then
    save_cred
    # 以前の情報での接続や失敗の記録を消してから、やり直す
    systemctl stop "$mount" 2>/dev/null || true
    systemctl reset-failed "$mount" "$automount" 2>/dev/null || true
    systemctl restart "$automount"
else
    backup=/etc/fstab.bak-$(date +%Y%m%d%H%M%S)
    cp /etc/fstab "$backup"
    mkdir -p "$dir"
    save_cred
    opts="credentials=$cred,uid=$uid,gid=$gid,file_mode=0644,dir_mode=0755,nosuid,nodev,soft"
    opts="$opts,noauto,nofail,_netdev,x-systemd.automount,x-systemd.idle-timeout=10min,x-systemd.mount-timeout=15s"
    # 既存の最終行に改行がなくても壊れないよう、空行を挟む
    printf '\n%s %s cifs %s 0 0\n' "$share" "$dir" "$opts" >>/etc/fstab
    echo "Added to /etc/fstab (backup: $backup)."
    systemctl daemon-reload
    systemctl start "$automount"
fi

echo "Testing..."
if ls "$dir" >/dev/null; then
    echo "OK: $share is available at $dir"
else
    echo "Could not open $dir. Reason:" >&2
    journalctl -b -u "$mount" -n 8 -o cat --no-pager 2>/dev/null | grep 'mount error' | tail -n 1 >&2 || true
    echo "If it says \"Permission denied\", run this script again to re-enter the user name and password." >&2
    exit 1
fi
