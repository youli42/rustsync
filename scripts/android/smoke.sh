#!/usr/bin/env bash
# Run only on a fresh emulator. The Google APIs image translates the ARM64 APK.
set -euo pipefail
package=org.rustsync.mobile
out=target/android-launch
mkdir -p "$out"

diagnostics() {
    adb -e logcat -d > "$out/logcat.txt" || true
    adb -e shell dumpsys activity activities > "$out/activities.txt" || true
    adb -e exec-out screencap -p > "$out/screen.png" || true
    adb -e logcat -b crash -d || true
}
trap 'if (( $? != 0 )); then diagnostics; fi' EXIT

adb -e shell getprop ro.product.cpu.abilist
# On a disposable upgrade fixture, keep the preinstalled app's data.
# The named plain folder must already have history and a reachable peer.
fixture=${RUSTSYNC_SMOKE_FOLDER:-}
install=()
if [[ -n "$fixture" ]]; then
    [[ "$fixture" =~ ^[a-zA-Z0-9_-]+$ ]]
    install+=(-r)
fi
adb -e install "${install[@]}" --abi arm64-v8a "${1:?expected a signed release APK}"
for attempt in 1 2; do
    echo "Cold start $attempt"
    adb -e shell am force-stop "$package"
    adb -e logcat -c
    adb -e shell am start -W -n "$package/.MainActivity" | tee "$out/start-$attempt.txt"
    # Android can return Status: ok even when onCreate immediately crashes.
    grep -q '^Status: ok' "$out/start-$attempt.txt"
    sleep 5
    adb -e shell pidof "$package"
    adb -e shell dumpsys activity activities > "$out/activities.txt"
    grep -E 'topResumedActivity=.*org\.rustsync\.mobile/\.MainActivity' "$out/activities.txt"
    # Wait for the WebView to render, using a fresh dump on every poll.
    for poll in 1 2 3; do
        xml="/sdcard/window-$attempt-$poll.xml"
        adb -e shell uiautomator dump "$xml"
        adb -e exec-out cat "$xml" > "$out/window.xml" || continue
        if grep -q '同步文件夹' "$out/window.xml" &&
            { [[ -z "$fixture" ]] || grep -Fq "$fixture" "$out/window.xml"; }; then
            break
        fi
        echo "Waiting for home screen ($poll/3)"
        sleep 2
    done
    if ! grep -q '同步文件夹' "$out/window.xml"; then
        echo "RustSync home screen did not appear" >&2
        exit 1
    fi
    if [[ -n "$fixture" ]]; then
        grep -Fq "$fixture" "$out/window.xml"
        cp "$out/window.xml" "$out/folder-$attempt.xml"
    fi
    adb -e logcat -b crash -d > "$out/crash.txt"
    if grep -Fq "$package" "$out/crash.txt"; then
        echo "Crash detected during startup" >&2
        exit 1
    fi
done

if [[ -n "$fixture" ]]; then
    # Force-stop would unregister the scheduled job. Kill only after HOME.
    adb -e shell input keyevent KEYCODE_HOME
    for _ in {1..15}; do
        adb -e shell am kill "$package"
        adb -e shell pidof "$package" >/dev/null || break
        sleep 1
    done
    if adb -e shell pidof "$package" >/dev/null; then
        echo "UI process still running" >&2
        exit 1
    fi
    adb -e logcat -c
    adb -e shell cmd jobscheduler run -f "$package" 48222
    for _ in {1..120}; do
        adb -e logcat -d -s RustSyncJob:I > "$out/background.log"
        grep -q 'Completed repositories:' "$out/background.log" && break
        sleep 2
    done
    grep -Eq 'Completed repositories: [1-9][0-9]*' "$out/background.log"
fi
