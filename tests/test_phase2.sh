#!/usr/bin/env bash
# Phase 2 verification script: launches a real `dbus-daemon`, attaches `logind-shim`,
# and exercises org.freedesktop.login1 Manager, Session, Seat, and PowerOff via gdbus/dbus-send.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
LOGIND="$ROOT/target/aarch64-linux-android/release/logind-shim"
TMP="$(mktemp -d)"
BUS_PID=""
LOGIND_PID=""
cleanup() {
    [[ -n "$LOGIND_PID" ]] && kill "$LOGIND_PID" 2>/dev/null || true
    [[ -n "$BUS_PID" ]] && kill "$BUS_PID" 2>/dev/null || true
    rm -rf "$TMP"
}
trap cleanup EXIT

if [[ ! -x "$LOGIND" ]]; then
    cargo build --release --manifest-path "$ROOT/Cargo.toml" --target aarch64-linux-android -p logind-shim
fi

BUS_SOCK="$TMP/system_bus_socket"
SHUTDOWN_FILE="$TMP/power_action"

cat > "$TMP/dbus.conf" <<EOF
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path=$BUS_SOCK</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*"/>
    <allow own="*"/>
    <allow receive_sender="*"/>
  </policy>
</busconfig>
EOF

echo "==> Starting dbus-daemon on $BUS_SOCK"
dbus-daemon --config-file="$TMP/dbus.conf" --nofork --nopidfile &
BUS_PID=$!
for _ in $(seq 1 40); do
    [[ -S "$BUS_SOCK" ]] && break
    sleep 0.05
done
[[ -S "$BUS_SOCK" ]]

echo "==> Starting logind-shim"
"$LOGIND" --bus-socket "$BUS_SOCK" --uid 1000 --user ubuntu --shutdown-file "$SHUTDOWN_FILE" &
LOGIND_PID=$!
sleep 0.3

export DBUS_SESSION_BUS_ADDRESS="unix:path=$BUS_SOCK"

echo "==> Checking GetSessionByPID"
out="$(gdbus call --session --dest org.freedesktop.login1 \
    --object-path /org/freedesktop/login1 \
    --method org.freedesktop.login1.Manager.GetSessionByPID 1234)"
echo "    $out"
[[ "$out" == *"/org/freedesktop/login1/session/c1"* ]]

echo "==> Checking CanPowerOff / CanSuspend"
cp_off="$(gdbus call --session --dest org.freedesktop.login1 \
    --object-path /org/freedesktop/login1 \
    --method org.freedesktop.login1.Manager.CanPowerOff)"
cp_sus="$(gdbus call --session --dest org.freedesktop.login1 \
    --object-path /org/freedesktop/login1 \
    --method org.freedesktop.login1.Manager.CanSuspend)"
echo "    CanPowerOff=$cp_off CanSuspend=$cp_sus"
[[ "$cp_off" == *"'yes'"* ]]
[[ "$cp_sus" == *"'no'"* ]]

echo "==> Checking Session.Active & Seat.CanGraphical"
active="$(gdbus call --session --dest org.freedesktop.login1 \
    --object-path /org/freedesktop/login1/session/c1 \
    --method org.freedesktop.DBus.Properties.Get org.freedesktop.login1.Session Active)"
cangraph="$(gdbus call --session --dest org.freedesktop.login1 \
    --object-path /org/freedesktop/login1/seat/seat0 \
    --method org.freedesktop.DBus.Properties.Get org.freedesktop.login1.Seat CanGraphical)"
echo "    Session.Active=$active Seat.CanGraphical=$cangraph"
[[ "$active" == *"true"* ]]
[[ "$cangraph" == *"true"* ]]

echo "==> Checking Lock / Unlock / LockedHint"
gdbus call --session --dest org.freedesktop.login1 \
    --object-path /org/freedesktop/login1/session/c1 \
    --method org.freedesktop.login1.Session.Lock >/dev/null
hint1="$(gdbus call --session --dest org.freedesktop.login1 \
    --object-path /org/freedesktop/login1/session/c1 \
    --method org.freedesktop.DBus.Properties.Get org.freedesktop.login1.Session LockedHint)"
[[ "$hint1" == *"true"* ]]
gdbus call --session --dest org.freedesktop.login1 \
    --object-path /org/freedesktop/login1/session/c1 \
    --method org.freedesktop.login1.Session.Unlock >/dev/null
hint2="$(gdbus call --session --dest org.freedesktop.login1 \
    --object-path /org/freedesktop/login1/session/c1 \
    --method org.freedesktop.DBus.Properties.Get org.freedesktop.login1.Session LockedHint)"
[[ "$hint2" == *"false"* ]]
echo "    Lock/Unlock OK ($hint1 -> $hint2)"

echo "==> Checking PowerOff marker file"
gdbus call --session --dest org.freedesktop.login1 \
    --object-path /org/freedesktop/login1 \
    --method org.freedesktop.login1.Manager.PowerOff false >/dev/null
[[ "$(cat "$SHUTDOWN_FILE")" == "poweroff" ]]
echo "    PowerOff marker OK"

echo "ALL PHASE 2 LOGIND-SHIM D-BUS TESTS PASSED!"
