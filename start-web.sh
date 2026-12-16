#!/bin/sh
set -eu
umask 077
cd -P "$(dirname "$0")"
[ -x ./rustsync ] || { echo 'Place this script beside the executable rustsync (chmod +x rustsync).' >&2; exit 1; }
mkdir -p portable
cd portable
mkdir -p config data files
if [ ! -e config/token ]; then
    openssl rand -hex 32 > config/token.tmp
    mv config/token.tmp config/token
fi
if [ ! -e config/key.pem ] && [ ! -e config/cert.pem ]; then
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 365 \
        -subj /CN=localhost -addext subjectAltName=IP:127.0.0.1 \
        -keyout config/key.pem -out config/cert.pem
fi
echo 'Web: https://127.0.0.1:8484'
printf 'View login token in another terminal: cat "%s/config/token"\n' "$PWD"
openssl x509 -in config/cert.pem -noout -sha256 -fingerprint
exec ../rustsync daemon --web 127.0.0.1:8484 --bind 0.0.0.0:48223 \
    --socket ./control.sock --config ./config --data ./data --root ./files
