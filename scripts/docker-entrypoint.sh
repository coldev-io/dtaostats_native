#!/bin/sh
# Never run the service as root. It runs as whoever owns /data, so the files belong to you on
# the host. If /data is owned by root (Docker created it), it is handed to user 65534 first.
set -e
mkdir -p /data
uid=$(stat -c %u /data)
gid=$(stat -c %g /data)
if [ "$uid" = "0" ]; then
  uid=65534
  gid=65534
  chown "$uid:$gid" /data || true
fi
exec setpriv --reuid="$uid" --regid="$gid" --clear-groups "$@"
