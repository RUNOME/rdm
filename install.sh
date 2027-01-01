#!/bin/sh
# Installs or removes rdm after it was built with "cargo build --release".
set -eu
cd "$(dirname "$0")"
built=${CARGO_TARGET_DIR:-target}/release
# Packages set DESTDIR to collect the files in a folder.
root=${DESTDIR:-}
files="\
755 $built/rdm /usr/bin/rdm
755 $built/rdm-session /usr/lib/rdm/rdm-session
644 data/rdm.service /usr/lib/systemd/system/rdm.service
644 data/rdm-failed.service /usr/lib/systemd/system/rdm-failed.service
644 data/rdm.sysusers /usr/lib/sysusers.d/rdm.conf
644 data/rdm.tmpfiles /usr/lib/tmpfiles.d/rdm.conf
644 data/rdm-password.pam /usr/lib/pam.d/rdm-password
644 data/rdm-greeter.pam /usr/lib/pam.d/rdm-greeter
644 data/rdm-autologin.pam /usr/lib/pam.d/rdm-autologin
644 data/rdm.dbus.conf /usr/share/dbus-1/system.d/rdm.conf
644 data/rdm.cil /usr/share/rdm/rdm.cil
755 data/old-login-screen /usr/share/rdm/old-login-screen
755 data/rdm.openrc /usr/share/rdm/openrc
755 data/rdm.runit /usr/share/rdm/runit"

case ${1:-install} in
install)
    echo "$files" | while read -r _ source _; do
        [ -f "$source" ] || { echo "$source is missing, run 'cargo build --release' first" >&2; exit 1; }
    done
    echo "$files" | while read -r mode source place; do
        install -Dm"$mode" "$source" "$root$place"
    done
    if [ -z "$root" ]; then
        systemd-sysusers rdm.conf
        systemd-tmpfiles --create rdm.conf
        systemctl daemon-reload
        if [ -e /sys/fs/selinux/enforce ]; then
            semodule -i /usr/share/rdm/rdm.cil
            restorecon -RF /usr/bin/rdm /usr/lib/rdm /var/lib/rdm
        fi
        echo "Run 'systemctl enable rdm' to use this login screen from the next start on."
    fi
    ;;
remove)
    if [ -z "$root" ] && [ -e /sys/fs/selinux/enforce ]; then
        semodule -r rdm
    fi
    echo "$files" | while read -r _ _ place; do
        rm -f "$root$place"
    done
    ;;
*)
    echo "usage: ./install.sh [install|remove]" >&2
    exit 2
    ;;
esac
