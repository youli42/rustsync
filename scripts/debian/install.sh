#!/bin/sh
# First install only. Usage: install.sh ./rustsync 10.10.10.11
set -eu
bin=$(realpath "$1")
addr=$2
case "$addr" in ''|*[!0-9.]*) exit 2;; esac
ip -4 -o address | awk '{print $4}' | cut -d/ -f1 | grep -Fxq "$addr"
unit=$(dirname "$0")/rustsync.service
test -f "$unit"
test -x "$bin"
for path in /etc/rustsync /srv/rustsync /var/lib/rustsync /usr/local/bin/rustsync /etc/systemd/system/rustsync.service; do
  if test -e "$path"; then echo "Already exists: $path" >&2; exit 1; fi
done
umask 077
useradd --system --user-group --home-dir /var/lib/rustsync --shell /usr/sbin/nologin rustsync
install -d -o rustsync -g rustsync -m 0700 /srv/rustsync
install -d -o root -g rustsync -m 0750 /etc/rustsync
openssl rand -hex 32 > /etc/rustsync/token
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -sha256 -nodes -days 365 \
    -subj "/CN=$addr" -addext "subjectAltName=IP:$addr" \
    -keyout /etc/rustsync/key.pem -out /etc/rustsync/cert.pem
printf 'WEB=%s:8484\nPEER=%s:48223\n' "$addr" "$addr" >/etc/rustsync/listen
chgrp rustsync /etc/rustsync/token /etc/rustsync/*.pem
chmod 0640 /etc/rustsync/token /etc/rustsync/*.pem
install -m 0755 "$bin" /usr/local/bin/rustsync
install -m 0644 "$unit" /etc/systemd/system/rustsync.service
systemctl daemon-reload
systemctl enable --now rustsync.service
