#!/usr/bin/env bash
# Smoke test for the bundled server's service control.
#
# Runs as root inside a container where mc-supervisor is already running, and
# uses the same commands the backend sends over SSH (systemctl, sudo, the
# console pipe). It runs in two settings:
#
#   - against a stand-in server, by docker/mc/test/run-local.sh (seconds, no
#     Java or image build needed)
#   - against the real image and real PaperMC, in the bundled-server workflow
#
# Settings (environment):
#   BOOT_TIMEOUT          seconds to wait for the server to finish starting (300)
#   RESTART_DELAY_SECS    the supervisor's crash-restart delay (10)
#   IMAGE_CHECKS          1 to also check what only the real image has (1)
set -euo pipefail

BOOT_TIMEOUT="${BOOT_TIMEOUT:-300}"
RESTART_DELAY_SECS="${RESTART_DELAY_SECS:-10}"
IMAGE_CHECKS="${IMAGE_CHECKS:-1}"

readonly MC_HOME=/opt/minecraft
readonly LOG="$MC_HOME/server/logs/latest.log"
readonly FIFO="$MC_HOME/console.fifo"
readonly PID_FILE=/run/minecraft/server.pid

pass() { echo "ok   - $*"; }
fail() {
  echo "FAIL - $*" >&2
  exit 1
}

# wait_until <description> <timeout seconds> <command...>
wait_until() {
  local desc="$1" timeout="$2"
  shift 2
  local deadline=$(( SECONDS + timeout ))
  until "$@" >/dev/null 2>&1; do
    [ "$SECONDS" -lt "$deadline" ] || fail "timed out after ${timeout}s waiting for: $desc"
    sleep 1
  done
}

is_active() { systemctl is-active --quiet minecraft; }
is_inactive() { ! systemctl is-active --quiet minecraft; }
server_pid() { cat "$PID_FILE" 2>/dev/null; }
pid_is_not() { local now; now="$(server_pid)" && [ -n "$now" ] && [ "$now" != "$1" ]; }
log_has() { grep -qF -- "$1" "$LOG"; }

# The exact line the backend's fifo_command runs to send a console command.
console_send() {
  printf '%s\n' "$1" | timeout 5 tee -a "$FIFO" > /dev/null
}

# A server only runs console commands once it has finished starting, so a
# marker sent through the console and then seen in the log proves this start is
# complete. Reading the log for the usual "Done" line would not: until the new
# server rotates it, the log still holds the line from the start before.
boot_count=0
wait_for_boot() {
  boot_count=$(( boot_count + 1 ))
  local marker="smoke-boot-$boot_count"
  wait_until "the service to be active" 60 is_active
  wait_until "the console pipe to accept a command" 60 console_send "say $marker"
  wait_until "the server to finish starting" "$BOOT_TIMEOUT" log_has "$marker"
}

# ── 1. The supervisor starts the server on its own ────────────────────────────
wait_for_boot
pass "server comes up without being asked"

pid="$(server_pid)"
owner="$(stat -c %U "/proc/$pid")"
[ "$owner" = minecraft ] || fail "server runs as '$owner', expected 'minecraft'"
pass "server runs as the minecraft user"

# ── 2. Status, as the backend's metrics script reads it ───────────────────────
[ "$(systemctl is-active minecraft)" = active ] || fail "is-active did not print 'active'"
ts="$(systemctl show minecraft --property=ActiveEnterTimestamp)"
echo "$ts" | grep -Eq '^ActiveEnterTimestamp=[A-Z][a-z]{2} [0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2} UTC$' \
  || fail "unexpected start time: '$ts'"
pass "is-active and the start time read as they do under systemd"

# ── 3. Console commands reach the server ──────────────────────────────────────
console_send "say smoke-test-one" || fail "console write was not accepted"
wait_until "the console command to show in the log" 30 log_has "smoke-test-one"
pass "console pipe delivers commands"

# ── 4. Stop ───────────────────────────────────────────────────────────────────
sudo systemctl stop minecraft || fail "stop returned an error"
is_inactive || fail "service still active after stop"
wait_until "the pid file to be removed" 5 test ! -e "$PID_FILE"
out="$(systemctl is-active minecraft || true)"
[ "$out" = inactive ] || fail "is-active printed '$out' after stop"
code=0
systemctl is-active minecraft > /dev/null || code=$?
[ "$code" -eq 3 ] || fail "is-active exit code was $code after stop, expected 3"
pass "stop takes the server down"

if console_send "say should-not-arrive"; then
  fail "console write was accepted while the server is down"
fi
pass "console pipe refuses commands while the server is down"

sleep 3
is_inactive || fail "server came back on its own after a stop"
pass "a stopped server stays stopped"

# ── 5. Start ──────────────────────────────────────────────────────────────────
sudo systemctl start minecraft || fail "start returned an error"
wait_for_boot
if log_has "should-not-arrive"; then
  fail "a command sent while the server was down ran after the next start"
fi
pass "start brings the server back, with nothing left over in the console pipe"

# ── 6. Restart, blocking ──────────────────────────────────────────────────────
before="$(server_pid)"
systemctl restart minecraft || fail "restart returned an error"
is_active || fail "service not active after restart"
pid_is_not "$before" || fail "restart did not replace the server process"
wait_for_boot
pass "restart replaces the server process"

# ── 7. Restart without waiting (plugin install uses this) ─────────────────────
before="$(server_pid)"
started=$SECONDS
sudo systemctl restart --no-block minecraft || fail "restart --no-block returned an error"
elapsed=$(( SECONDS - started ))
[ "$elapsed" -le 3 ] || fail "restart --no-block took ${elapsed}s to return"
wait_until "the background restart to replace the server" 120 pid_is_not "$before"
wait_for_boot
pass "restart --no-block returns at once and the restart still happens"

# ── 8. A crash is restarted ───────────────────────────────────────────────────
before="$(server_pid)"
kill -KILL "$before"
wait_until "the supervisor to restart a crashed server" $(( RESTART_DELAY_SECS + 60 )) pid_is_not "$before"
wait_for_boot
pass "a crashed server is restarted"

# ── 9. "stop" typed in the console is honoured ────────────────────────────────
console_send "stop" || fail "console write was not accepted"
wait_until "the server to stop from its own console" 90 is_inactive
sleep $(( RESTART_DELAY_SECS + 5 ))
is_inactive || fail "server restarted after a clean console stop"
pass "a console stop is left alone, not treated as a crash"

sudo systemctl start minecraft || fail "start after a console stop returned an error"
wait_for_boot
pass "start works after a console stop"

# ── 10. What the backend's other remote commands rely on ──────────────────────
sudo chown minecraft:minecraft "$MC_HOME/server/logs" \
  || fail "the chown the backend runs after writing files failed"
pass "sudo chown to the minecraft user works"

if systemctl restart nginx 2> /dev/null; then
  fail "the systemctl stand-in accepted a unit it does not manage"
fi
if sudo -u nobody true 2> /dev/null; then
  fail "the sudo stand-in accepted an option it does not support"
fi
pass "the stand-ins refuse what they do not support"

if [ "$IMAGE_CHECKS" = 1 ]; then
  for tool in java mcrcon rsync zstd xz ss vmstat pgrep python3; do
    command -v "$tool" > /dev/null || fail "'$tool' is missing from the image"
  done
  pass "the tools the backend calls are installed"

  "$MC_HOME/venv/bin/python3" -c 'import nbtlib' \
    || fail "the player-data Python environment cannot import nbtlib"
  pass "the player-data Python environment has nbtlib"

  for script in world-backup.sh world-switch.sh give-item.py get-player-data.py; do
    [ -f "$MC_HOME/scripts/$script" ] || fail "scripts/$script is missing from the data volume"
  done
  [ -x "$MC_HOME/scripts/world-backup.sh" ] || fail "world-backup.sh is not executable"
  pass "the host scripts are in place"
fi

echo "All checks passed."
