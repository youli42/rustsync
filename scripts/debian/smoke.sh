#!/bin/sh
# Run against an isolated daemon. No systemd privileges required.
set -eu
umask 077
bin=$(realpath "$1")
dir=$(mktemp -d)
peer=127.0.0.1:0
web=127.0.0.1:${RUSTSYNC_TEST_PORT:-38484}
pid=
stop() {
    if [ -n "$pid" ]; then
        kill -TERM "$pid" 2>/dev/null || true
        wait "$pid"
        pid=
    fi
}
cleanup() {
    stop || true
    test -z "$pid" && rm -rf -- "$dir"
}
trap cleanup EXIT
mkdir "$dir/data" "$dir/root"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 \
    -subj /CN=localhost -addext subjectAltName=IP:127.0.0.1 \
    -keyout "$dir/key.pem" -out "$dir/cert.pem"
openssl rand -hex 32 > "$dir/token"
printf 'Authorization: Bearer %s\n' "$(cat "$dir/token")" > "$dir/header"
ctl() { "$bin" ctl --socket "$dir/socket" "$@"; }
request() {
    curl -sS --max-time 10 --noproxy '*' --cacert "$dir/cert.pem" \
        -H 'Content-Type: application/json' "$@"
}
api() {
    request --fail-with-body -H "@$dir/header" --data "$2" "https://$web/api/$1"
}
start() {
    "$bin" daemon --web "$web" --bind "$peer" --socket "$dir/socket" \
        --data "$dir/data" --root "$dir/root" --config "$dir" &
    pid=$!
    for i in $(seq 1 100); do
        kill -0 "$pid"
        if [ -S "$dir/socket" ] && ctl list > /dev/null; then return; fi
        sleep .1
    done
    exit 1
}
start
# Close the read side before the CLI writes and check its own exit status.
mkfifo "$dir/early-close"
: < "$dir/early-close" &
reader=$!
ctl list > "$dir/early-close"
wait "$reader"
test "$(request -o /dev/null -w '%{http_code}' --data '{}' "https://$web/api/status")" = 401
request -f "https://$web/web.mjs" | grep -q webBridge
ln -s "$dir/data" "$dir/root/link"
request -f "https://$web/server-directory-picker.mjs" | grep -q directoryPicker
api list_directories '{"directory":"","purpose":"start"}' | grep -q '"entries"'
if api list_directories '{"directory":"missing","purpose":"start"}' >/dev/null; then exit 1; fi
test ! -e "$dir/root/missing"
if api create_directory '{"directory":"link","name":"inside","purpose":"join"}' >/dev/null; then exit 1; fi
if api create_directory '{"directory":"","name":"../outside","purpose":"join"}' >/dev/null; then exit 1; fi
test ! -e "$dir/outside"
api create_directory '{"directory":"","name":"photos","purpose":"start"}'
api list_directories '{"directory":"","purpose":"default"}' | grep -q '"name":"photos"'
if api create_directory '{"directory":"","name":"photos","purpose":"start"}' >/dev/null; then exit 1; fi
if ctl create link || ctl create ../outside || ctl create link/inside || ctl create .disks/hidden || ctl create /etc; then exit 1; fi
test ! -e "$dir/data/inside"
location() {
    printf '{"disk":"%s","directory":"%s","reserve":%s}' "$dir/root" "$1" "$2" | ctl call set_location > /dev/null
}
if location ../outside 3 || location link/sub 3; then exit 1; fi
location nested/default 3
api create_directory '{"directory":"","name":"inbox","purpose":"join"}'
test -d "$dir/root/nested/default/inbox"
ctl create albums/2026
if api list_directories '{"directory":"albums/2026","purpose":"migrate"}' >/dev/null; then exit 1; fi
test -d "$dir/root/nested/default/albums/2026/.RustSync"
if ctl create albums/2026/child; then exit 1; fi
test ! -e "$dir/root/nested/default/albums/2026/child"
echo preserved > "$dir/root/nested/default/albums/2026/test"
ctl pause 2026
ctl call migrate_share <<EOF
{"id":"2026","disk":"$dir/root","directory":"archive/photos"}
EOF
test "$(cat "$dir/root/archive/photos/test")" = preserved
test "$(cat "$dir/root/nested/default/albums/2026/test")" = preserved
stop
start
ctl list | grep -q archive/photos
ctl create check
test -d "$dir/root/nested/default/check/.RustSync"
ctl stop check
ctl stop photos
location "" 1000000000
if ctl create too-full; then exit 1; fi
location "" 3
id=$(ctl create sample)
api status '{}' | grep -Fq "$id"
api plugin_manager '{"request":{"action":"toggle","plugin":"org.rustsync.webdav","enabled":true}}' >/dev/null
api service_plugins '{}' | grep -q 'org.rustsync.webdav'
dav=127.0.0.1:${RUSTSYNC_DAV_TEST_PORT:-38485}
api service_command '{"plugin":"org.rustsync.webdav","id":"sample","change":{"action":"grant","name":"editor","root":"","role":"write"}}' |
    python3 -c 'import json,sys; print("user = \"editor:" + json.load(sys.stdin)["password"] + "\"")' > "$dir/dav-login"
api service_command "{\"plugin\":\"org.rustsync.webdav\",\"id\":\"sample\",\"change\":{\"action\":\"enable\",\"bind\":\"$dav\"}}" |
    python3 -c 'import json,sys; print(json.load(sys.stdin)["certificate"])' > "$dir/dav.pem"
dav_request() {
    curl --noproxy '*' --max-time 10 -sS --cacert "$dir/dav.pem" --config "$dir/dav-login" "$@"
}
dav_request -f -T "$dir/dav.pem" "https://$dav/share"
cmp "$dir/dav.pem" "$dir/root/sample/share"
test "$(dav_request -X DELETE -o /dev/null -w '%{http_code}' "https://$dav/share")" = 403
api rebuild_storage '{"id":"sample","target":"blocks","confirmed":true}'
test ! -e "$dir/root/sample/share"
dav_request -f "https://$dav/share" | cmp "$dir/dav.pem" -
api set_sync_paused '{"id":"sample","paused":true}'
ctl list | grep -q '"paused": true'
stop
start
ctl list | grep -q '"paused": true'
ctl resume sample
dav_request -f "https://$dav/share" | cmp "$dir/dav.pem" -
api rebuild_storage '{"id":"sample","target":"files","confirmed":true}'
cmp "$dir/dav.pem" "$dir/root/sample/share"
api service_command '{"plugin":"org.rustsync.webdav","id":"sample","change":{"action":"revoke","name":"editor"}}' | grep -q '"enabled":false'
api list_folders '{}' | grep -q '"paused":false'
ctl mode sample selective
api status '{}' | grep -q '"mode":"selective"'
echo example > "$dir/root/sample/file"
ctl sync sample
api list_folders '{}' | grep -q '"path":"file"'
ctl stop sample
test "$(cat "$dir/root/sample/file")" = example
echo "HTTPS, CLI, root confinement and restart passed"

stop
cp "$bin" "$dir/rustsync"
base="$dir/portable"
run_web() {
    "$dir/rustsync" web --port "${web##*:}" "$@" &
    pid=$!
    for i in $(seq 1 100); do
        kill -0 "$pid"
        if [ -S "$base/control.sock" ] && "$bin" ctl --socket "$base/control.sock" list >/dev/null; then return; fi
        sleep .1
    done
    exit 1
}
session() {
    curl --noproxy '*' --max-time 10 --cacert "$base/config/cert.pem" -sS \
        -H 'Content-Type: application/json' "$@" "https://$web/session"
}
run_web
test -d "$base/data" && test -d "$base/files"
test ! -e "$base/config/password"
session -H "Origin: https://$web" -d '{}' --fail | grep -Eq '^"[0-9a-f]{64}"$'
test "$(session -H 'Origin: https://other.invalid' -d '{}' -o /dev/null -w '%{http_code}')" = 403
stop
# Seed the verifier so CI needs no interactive terminal.
python3 - "$base/config/password" <<'PY'
import hashlib, os, pathlib, sys
salt = os.urandom(16)
pathlib.Path(sys.argv[1]).write_bytes(salt + hashlib.pbkdf2_hmac('sha256', b'test-only-password', salt, 600000))
PY
run_web --lan
test "$(session -d '{"password":"wrong"}' -o /dev/null -w '%{http_code}')" = 401
session -d '{"password":"test-only-password"}' --fail | grep -Eq '^"[0-9a-f]{64}"$'
echo "Portable HTTPS and password login passed"
