# shellcheck shell=bash
# Shared paths and helpers for the bundled Minecraft server's supervisor
# (mc-supervisor) and its control command (mcctl). Sourced, never executed.
#
# The variables are read by the scripts that source this file, which shellcheck
# cannot see from here.
# shellcheck disable=SC2034

MC_HOME="${MC_HOME:-/opt/minecraft}"
MC_SERVER_DIR="$MC_HOME/server"
MC_FIFO="$MC_HOME/console.fifo"
MC_USER="${MC_USER:-minecraft}"

# Runtime state. It lives outside the data volume, and the supervisor resets it
# on every start, so nothing stale survives a container restart.
MC_STATE_DIR="${MC_STATE_DIR:-/run/minecraft}"
MC_DESIRED_FILE="$MC_STATE_DIR/desired"       # one line: "<up|down> <request id>"
MC_PID_FILE="$MC_STATE_DIR/server.pid"
MC_STARTED_FILE="$MC_STATE_DIR/started-at"    # epoch seconds
MC_LOCK_FILE="$MC_STATE_DIR/control.lock"

# The wanted-state file holds the latest request: the state ("up" or "down")
# and an id that is new for every request. The supervisor compares requests to
# tell whether anyone has asked for anything since the server last started,
# which is how it tells a stop it was asked for from the server stopping itself.

# Print the latest request (the whole line), or nothing if there is none yet.
mc_request() {
  cat "$MC_DESIRED_FILE" 2>/dev/null || true
}

# Print the wanted state. "down" when the supervisor has not written one yet.
mc_desired() {
  local request
  request="$(mc_request)"
  if [ -z "$request" ]; then
    echo down
  else
    echo "${request%% *}"
  fi
}

# Record a new request for the given state ("up" or "down"). Written to a
# temporary file and renamed, so a reader never sees a half-written line.
mc_set_desired() {
  printf '%s %s.%s.%s\n' "$1" "$$" "$RANDOM" "$(date +%s%N)" > "$MC_DESIRED_FILE.tmp"
  mv -f "$MC_DESIRED_FILE.tmp" "$MC_DESIRED_FILE"
}

# Print the server's PID and return 0 if it is running; return 1 otherwise.
mc_server_pid() {
  local pid stat state
  pid="$(cat "$MC_PID_FILE" 2>/dev/null)" || return 1
  [ -n "$pid" ] || return 1
  stat="$(cat "/proc/$pid/stat" 2>/dev/null)" || return 1
  # /proc/<pid>/stat is "pid (name) state ...". The name may hold spaces, so
  # take the field after the last ")". A zombie (Z) has exited and only waits
  # to be reaped, so it does not count as running.
  state="${stat##*) }"
  state="${state%% *}"
  case "$state" in
    ""|Z|X) return 1 ;;
  esac
  printf '%s\n' "$pid"
}
