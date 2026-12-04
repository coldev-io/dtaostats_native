#!/bin/sh
# Runs the tool as an unprivileged user (uid DTAOSTATS_UID, default 1000)
# when that user can write /data, so a bind-mounted ./data works whoever
# owns it: if only root can write there, the tool runs as root instead.
set -e
uid="${DTAOSTATS_UID:-1000}"
gid="${DTAOSTATS_GID:-$uid}"
if [ "$(id -u)" = 0 ] && [ "$uid" != 0 ]; then
    as_user="setpriv --reuid=$uid --regid=$gid --clear-groups"
    if $as_user test -w /data; then
        exec $as_user "$@"
    fi
    echo "/data is not writable for uid $uid; running as root" >&2
fi
exec "$@"
